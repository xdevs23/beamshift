// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::attachments::AttachmentBlockDto;
use crate::harness::HarnessId;
use crate::subagent_invocation::ManagerSubagentInvocationDto;
use crate::terminal_import::ImportedSessionOriginDto;
use crate::{DraftKindWire, ScratchSummary};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerRole {
    System,
    User,
    Assistant,
    Tool,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerStatusKind {
    Interrupted,
    ScratchFolderRecreated,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerSubagentStatus {
    Running,
    Completed,
    Failed,
    Stopped,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ManagerCompactionReason {
    Automatic,
    Manual,
    Handoff {
        from_harness: HarnessId,
    },
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerApprovalDecisionKind {
    Approved,
    Denied,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerSkillInjectionPhase {
    SessionStart,
    TurnAddendum,
    ModelGuidance,
    SubagentStart,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerInjectedItemKind {
    Skill,
    Environment,
    ModelGuidance,
    ReviewProtocol,
    ReviewLens,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ManagerInjectedContextItemDto {
    pub id: String,
    pub title: String,
    pub kind: ManagerInjectedItemKind,
    pub content: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerSystemNoticeCategory {
    VmCpu,
    VmMemory,
    VmStorage,
    VmRescue,
    VmCleanup,
    #[default]
    System,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ManagerStreamKind {
    Text,
    Thinking,
    ToolCall {
        call_id: String,
        name: String,
        presentation: Box<ManagerToolPresentationDto>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffortLevel {
    None,
    Minimal,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    Maximum,
    #[serde(other)]
    Unknown,
}

impl ReasoningEffortLevel {
    pub const ALL: &'static [Self] = &[
        Self::None,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Maximum,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Maximum => "maximum",
            Self::Unknown => "unknown",
        }
    }

    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            Self::None | Self::Unknown => 0,
            Self::Minimal => 1,
            Self::Low => 2,
            Self::Medium => 3,
            Self::High => 4,
            Self::XHigh => 5,
            Self::Maximum => 6,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerToolCategory {
    Explore,
    Milestone,
    Other,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerToolKind {
    FileRead,
    Search,
    Command,
    BoardRead,
    BoardWrite,
    Web,
    Edit,
    Schema,
    Think,
    #[default]
    Other,
    #[serde(other)]
    Unknown,
}

impl ManagerToolKind {
    #[must_use]
    pub const fn category(self) -> ManagerToolCategory {
        match self {
            Self::FileRead
            | Self::Search
            | Self::Command
            | Self::BoardRead
            | Self::Web
            | Self::Schema => ManagerToolCategory::Explore,
            Self::BoardWrite => ManagerToolCategory::Milestone,
            Self::Edit | Self::Think | Self::Other => ManagerToolCategory::Other,
            Self::Unknown => ManagerToolCategory::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ManagerToolPresentationDto {
    #[serde(default)]
    pub kind: ManagerToolKind,
    pub label: String,
    pub summary: String,
    pub task_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_kind: Option<DraftKindWire>,
    pub draft_path: Option<String>,
    pub status_label: Option<String>,
    pub description: Option<String>,
    pub quotes: Vec<String>,
}

const PROGRESSIVE_TOOL_PREFIXES: &[(&str, &str)] = &[
    ("Submitted ", "Submitting "),
    ("Edited ", "Editing "),
    ("Spawned ", "Spawning "),
    ("Created ", "Creating "),
    ("Updated ", "Updating "),
    ("Moved ", "Moving "),
    ("Claimed ", "Claiming "),
    ("Released ", "Releasing "),
    ("Force-unclaimed ", "Force-unclaiming "),
    ("Commented ", "Commenting "),
    ("Added ", "Adding "),
    ("Opened ", "Opening "),
    ("Attached ", "Attaching "),
    ("Linked ", "Linking "),
    ("Unlinked ", "Unlinking "),
    ("Unlink ", "Unlinking "),
    ("Removed ", "Removing "),
    ("Remove ", "Removing "),
    ("Scheduled ", "Scheduling "),
    ("Canceled ", "Canceling "),
    ("Messaged ", "Messaging "),
    ("Stopped ", "Stopping "),
    ("Started ", "Starting "),
    ("Load ", "Loading "),
    ("Read ", "Reading "),
    ("Check ", "Checking "),
    ("Glob ", "Globbing "),
    ("Grep ", "Searching "),
    ("List ", "Listing "),
    ("Find ", "Finding "),
    ("Search ", "Searching "),
    ("Git ", "Checking git "),
];

const PROGRESSIVE_TOOL_EXACT: &[(&str, &str)] = &[
    ("Search", "Searching"),
    ("Glob", "Globbing"),
    ("Grep", "Searching"),
    ("Find", "Finding"),
    ("List", "Listing"),
];

const PROGRESSIVE_WEB_TOOL_PREFIXES: &[(&str, &str)] = &[
    ("Web search ", "Searching web "),
    ("Search web ", "Searching web "),
    ("Web fetch ", "Fetching "),
    ("Fetch ", "Fetching "),
];

#[must_use]
pub fn progressive_tool_label(label: &str) -> String {
    let trimmed = label.trim();
    for &(exact, progressive) in PROGRESSIVE_TOOL_EXACT {
        if trimmed == exact {
            return progressive.to_owned();
        }
    }
    for &(past, progressive) in PROGRESSIVE_TOOL_PREFIXES {
        if let Some(rest) = trimmed.strip_prefix(past) {
            return format!("{progressive}{rest}");
        }
    }
    trimmed.to_owned()
}

#[must_use]
pub fn progressive_tool_label_for_kind(kind: ManagerToolKind, label: &str) -> String {
    let trimmed = label.trim();
    match kind {
        ManagerToolKind::Command => trimmed.to_owned(),
        ManagerToolKind::Web => {
            for &(prefix, progressive) in PROGRESSIVE_WEB_TOOL_PREFIXES {
                if let Some(rest) = trimmed.strip_prefix(prefix) {
                    return format!("{progressive}{rest}");
                }
            }
            trimmed.to_owned()
        }
        ManagerToolKind::FileRead
        | ManagerToolKind::Search
        | ManagerToolKind::BoardRead
        | ManagerToolKind::BoardWrite
        | ManagerToolKind::Edit
        | ManagerToolKind::Schema
        | ManagerToolKind::Think
        | ManagerToolKind::Other
        | ManagerToolKind::Unknown => progressive_tool_label(trimmed),
    }
}

pub const MANAGER_PROJECT_MOUNT_PATH: &str = "/project";
pub const MAX_CUSTOM_MODEL_SLUG_LEN: usize = 256;
pub const MAX_CONVERSATION_TITLE_CHARS: usize = 120;
pub const CUSTOM_MODEL_DEFAULT_EFFORT: ReasoningEffortLevel = ReasoningEffortLevel::Medium;
pub const CUSTOM_MODEL_FALLBACK_EFFORTS: &[ReasoningEffortLevel] = ReasoningEffortLevel::ALL;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleRejection {
    Blank,
    TooLong {
        max_chars: usize,
        actual_chars: usize,
    },
}

impl fmt::Display for TitleRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blank => formatter.write_str("conversation title cannot be empty"),
            Self::TooLong {
                max_chars,
                actual_chars,
            } => write!(
                formatter,
                "conversation title has {actual_chars} characters, exceeding the {max_chars}-character limit"
            ),
        }
    }
}

impl Error for TitleRejection {}

const fn is_invisible_title_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

fn collapse_title_whitespace(raw: &str) -> String {
    let mut normalized = String::with_capacity(raw.len());
    let mut in_word = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            in_word = false;
        } else if !is_invisible_title_char(ch) {
            if !in_word && !normalized.is_empty() {
                normalized.push(' ');
            }
            normalized.push(ch);
            in_word = true;
        }
    }
    normalized
}

fn strip_markdown_heading_prefix(slice: &str) -> Option<&str> {
    let after_hashes = slice.trim_start_matches('#');
    if after_hashes.len() < slice.len() {
        after_hashes
            .chars()
            .next()
            .filter(|ch| ch.is_whitespace())
            .map(|_| after_hashes.trim_start())
    } else {
        None
    }
}

fn strip_title_label_prefix(slice: &str) -> Option<&str> {
    let without_label = slice
        .strip_prefix("**")
        .and_then(|rest| rest.get(..6).zip(rest.get(6..)))
        .and_then(|(head, tail)| {
            head.eq_ignore_ascii_case("title:")
                .then(|| tail.strip_prefix("**"))
                .flatten()
        })
        .or_else(|| {
            slice
                .strip_prefix('*')
                .and_then(|rest| rest.get(..6).zip(rest.get(6..)))
                .and_then(|(head, tail)| {
                    head.eq_ignore_ascii_case("title:")
                        .then(|| tail.strip_prefix('*'))
                        .flatten()
                })
        })
        .or_else(|| {
            slice
                .get(..6)
                .zip(slice.get(6..))
                .and_then(|(head, tail)| head.eq_ignore_ascii_case("title:").then_some(tail))
        })?;
    Some(without_label.trim_start())
}

fn strip_outer_auto_wrapper(slice: &str) -> Option<&str> {
    const PAIRS: &[(&str, &str)] = &[
        ("**", "**"),
        ("__", "__"),
        ("*", "*"),
        ("_", "_"),
        ("`", "`"),
        ("\"", "\""),
        ("'", "'"),
        ("\u{201C}", "\u{201D}"),
        ("\u{2018}", "\u{2019}"),
    ];
    for &(open, close) in PAIRS {
        if let Some(inner) = slice
            .strip_prefix(open)
            .and_then(|rest| rest.strip_suffix(close))
        {
            return Some(inner.trim());
        }
    }
    None
}

fn truncate_title_at_boundary(text: &str, max_chars: usize) -> String {
    let mut indices = text.char_indices();
    let Some((byte_end, next_ch)) = indices.nth(max_chars) else {
        return text.to_owned();
    };
    let prefix = &text[..byte_end];
    if next_ch.is_whitespace() {
        return prefix.trim_end().to_owned();
    }
    if let Some(last_space) = prefix.rfind(' ')
        && last_space > 0
    {
        return prefix[..last_space].trim_end().to_owned();
    }
    prefix.to_owned()
}

pub fn normalize_manual_conversation_title(raw: &str) -> Result<String, TitleRejection> {
    let normalized = collapse_title_whitespace(raw);
    let actual_chars = normalized.chars().count();
    if actual_chars == 0 {
        return Err(TitleRejection::Blank);
    }
    if actual_chars > MAX_CONVERSATION_TITLE_CHARS {
        return Err(TitleRejection::TooLong {
            max_chars: MAX_CONVERSATION_TITLE_CHARS,
            actual_chars,
        });
    }
    Ok(normalized)
}

pub fn normalize_auto_conversation_title(raw: &str) -> Result<String, TitleRejection> {
    let collapsed = collapse_title_whitespace(raw);
    let mut slice = collapsed.as_str();
    loop {
        let trimmed = slice.trim();
        let next = strip_markdown_heading_prefix(trimmed)
            .or_else(|| strip_title_label_prefix(trimmed))
            .or_else(|| strip_outer_auto_wrapper(trimmed));
        match next {
            Some(inner) if inner.len() < trimmed.len() => slice = inner,
            _ => {
                slice = trimmed;
                break;
            }
        }
    }
    let normalized = collapse_title_whitespace(slice);
    if normalized.is_empty() {
        return Err(TitleRejection::Blank);
    }
    Ok(truncate_title_at_boundary(
        &normalized,
        MAX_CONVERSATION_TITLE_CHARS,
    ))
}

#[must_use]
pub fn is_valid_custom_model_slug(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_CUSTOM_MODEL_SLUG_LEN
        && !raw.starts_with('-')
        && !raw.chars().any(|ch| ch.is_whitespace() || ch.is_control())
}

#[must_use]
pub fn normalize_custom_model_slug(raw: &str) -> Option<&str> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let trimmed = raw.trim();
    is_valid_custom_model_slug(trimmed).then_some(trimmed)
}

#[must_use]
pub fn is_placeholder_model_id(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.starts_with('<') && trimmed.ends_with('>')
}

#[must_use]
pub fn first_non_empty_line(raw: &str) -> Option<&str> {
    raw.lines().map(str::trim).find(|line| !line.is_empty())
}

#[must_use]
pub fn normalize_slash_command_name(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix('/').unwrap_or(trimmed);
    if stripped.is_empty()
        || stripped
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '/')
    {
        return None;
    }
    Some(stripped)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommandDescriptor {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ManagerBlockPayloadDto {
    Text {
        role: ManagerRole,
        content: String,
        queued_from: Option<i64>,
    },
    Attachment {
        role: ManagerRole,
        attachment: AttachmentBlockDto,
        #[serde(default)]
        queued_from: Option<i64>,
    },
    Thinking {
        content: String,
    },
    ToolCall {
        call_id: String,
        name: String,
        input: String,
        interactive: bool,
        presentation: ManagerToolPresentationDto,
    },
    ToolResult {
        call_id: String,
        source_block_id: i64,
        content: String,
        render_version: u32,
        task_id: Option<i64>,
        draft_path: Option<String>,
        status_label: Option<String>,
        description: Option<String>,
        quotes: Vec<String>,
    },
    ToolError {
        call_id: String,
        source_block_id: i64,
        message: String,
    },
    ApprovalRequest {
        call_block_id: i64,
        target: String,
        reason: String,
    },
    ApprovalDecision {
        for_block_id: i64,
        decision: ManagerApprovalDecisionKind,
        user_reason: Option<String>,
        system_reason: Option<String>,
        auto: bool,
    },
    Status {
        kind: ManagerStatusKind,
        detail: Option<String>,
    },
    TurnError {
        message: String,
    },
    TurnRetry {
        for_error_block_id: i64,
    },
    ModelSwitch {
        from_harness: Option<HarnessId>,
        from_model: Option<String>,
        to_harness: HarnessId,
        to_model: String,
        #[serde(default)]
        compacted: bool,
    },
    Compacted {
        #[serde(default)]
        reason: ManagerCompactionReason,
    },
    ScheduledWake {
        schedule_id: Option<i64>,
        label: Option<String>,
        prompt: String,
        fired_at: i64,
    },
    BoardNotification {
        from_cursor: i64,
        to_cursor: i64,
        event_count: u32,
        markdown: String,
        delivered_at: i64,
    },
    SubagentNotification {
        subagent_id: Option<i64>,
        role: String,
        status: ManagerSubagentStatus,
        summary: String,
        notified_at: i64,
    },
    SlashCommand {
        name: String,
        args: String,
        harness: String,
    },
    CommandOutput {
        content: String,
        is_error: bool,
    },
    SystemPrompt {
        content: String,
    },
    SkillInjection {
        phase: ManagerSkillInjectionPhase,
        items: Vec<ManagerInjectedContextItemDto>,
    },
    SystemNotice {
        #[serde(default)]
        category: ManagerSystemNoticeCategory,
        #[serde(default)]
        source: String,
        content: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerBlockDto {
    pub id: i64,
    pub created_at: i64,
    pub payload: ManagerBlockPayloadDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerStreamingTailDto {
    pub stream_id: String,
    pub kind: ManagerStreamKind,
    pub content: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerQueuedMessageDto {
    pub block_id: i64,
    pub content: String,
    #[serde(default)]
    pub attachments: Vec<AttachmentBlockDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerConversationSettingsDto {
    pub harness: HarnessId,
    pub model: String,
    pub reasoning_effort: ReasoningEffortLevel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManagerSettingsRequest {
    pub harness: HarnessId,
    pub model: String,
    pub reasoning_effort: ReasoningEffortLevel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetManagerBoardNotificationsRequest {
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameManagerConversationRequest {
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameManagerConversationResponse {
    pub conversation_id: i64,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegenerateManagerTitleResponse {
    pub conversation_id: i64,
    pub title: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationCheckoutMode {
    #[default]
    Worktree,
    InTree,
}

impl ConversationCheckoutMode {
    #[must_use]
    pub const fn is_worktree(&self) -> bool {
        matches!(self, Self::Worktree)
    }

    #[must_use]
    pub const fn is_in_tree(&self) -> bool {
        matches!(self, Self::InTree)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerConversationDto {
    pub id: i64,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch: Option<ScratchSummary>,
    pub parent_id: Option<i64>,
    pub inherited_block_count: i64,
    pub last_processed_block_id: i64,
    pub created_at: i64,
    #[serde(default)]
    pub board_notifications_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<i64>,
    #[serde(default)]
    pub is_running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    #[serde(default, skip_serializing_if = "ConversationCheckoutMode::is_worktree")]
    pub checkout_mode: ConversationCheckoutMode,
    #[serde(default)]
    pub checkout_pruned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_origin: Option<ImportedSessionOriginDto>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerRunStage {
    Preparing,
    BuildingVm,
    LaunchingVm,
    WaitingForAgent,
    ResumingHarness,
    CompactingHistory,
    StartingHarness,
    Working,
    #[serde(other)]
    Unknown,
}

impl ManagerRunStage {
    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Preparing => 1,
            Self::BuildingVm => 2,
            Self::LaunchingVm => 3,
            Self::WaitingForAgent => 4,
            Self::ResumingHarness => 5,
            Self::CompactingHistory => 6,
            Self::StartingHarness => 7,
            Self::Working => 8,
        }
    }

    #[must_use]
    pub const fn cold_boot_progress_bps(self) -> Option<u16> {
        match self {
            Self::Unknown => None,
            Self::Preparing => Some(1_000),
            Self::BuildingVm => Some(1_400),
            Self::LaunchingVm => Some(7_400),
            Self::WaitingForAgent => Some(8_600),
            Self::ResumingHarness => Some(8_800),
            Self::CompactingHistory => Some(9_100),
            Self::StartingHarness => Some(9_400),
            Self::Working => Some(ManagerRunStatusDto::MAX_PROGRESS_BPS),
        }
    }

    #[must_use]
    pub fn building_vm_progress_bps(sub_bps: u16) -> u16 {
        const MIN: u16 = 1_400;
        const MAX: u16 = 6_800;
        let span = u32::from(MAX - MIN);
        let max_bps = u32::from(ManagerRunStatusDto::MAX_PROGRESS_BPS);
        let clamped = u32::from(sub_bps.min(ManagerRunStatusDto::MAX_PROGRESS_BPS));
        let offset = (clamped * span) / max_bps;
        MIN + u16::try_from(offset).unwrap_or(MAX - MIN)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerNixProgressDto {
    pub builds_done: u64,
    pub builds_expected: u64,
    pub copies_done: u64,
    pub copies_expected: u64,
    pub download_done_bytes: u64,
    pub download_expected_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_derivation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_phase: Option<String>,
    #[serde(default)]
    pub querying: bool,
    #[serde(default)]
    pub fetching: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerRunStatusDto {
    pub stage: ManagerRunStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<HarnessId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nix: Option<ManagerNixProgressDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_bps: Option<u16>,
}

impl ManagerRunStatusDto {
    pub const MAX_PROGRESS_BPS: u16 = 10_000;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeReviewSkippedLensDto {
    pub id: String,
    pub title: String,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeReviewVerdictKind {
    Pending,
    Clean,
    Findings,
    Failed,
    Stopped,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CodeReviewVerdictDto {
    #[serde(default)]
    pub kind: CodeReviewVerdictKind,
    #[serde(default)]
    pub finding_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerSubagentReviewDto {
    pub review_group_id: i64,
    pub lens_id: String,
    pub lens_title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub workspace_subdir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_task_key: Option<String>,
    #[serde(default)]
    pub touched_file_count: u32,
    #[serde(default)]
    pub is_rereview: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_lenses: Vec<CodeReviewSkippedLensDto>,
    #[serde(default)]
    pub verdict: CodeReviewVerdictDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerSubagentDto {
    pub id: i64,
    pub parent_conversation_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_subagent_id: Option<i64>,
    pub role: String,
    pub workspace_subdir: String,
    pub harness: HarnessId,
    pub model: String,
    pub reasoning_effort: ReasoningEffortLevel,
    pub status: ManagerSubagentStatus,
    pub depth: u32,
    pub nudge_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub has_result: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_activity: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ManagerSubagentReviewDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopCodeReviewGroupResponse {
    pub review_group_id: i64,
    pub stopped: Vec<ManagerSubagentDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerSubagentListResponse {
    pub subagents: Vec<ManagerSubagentDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerSubagentDetailResponse {
    pub subagent: ManagerSubagentDto,
    pub task_prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation: Option<ManagerSubagentInvocationDto>,
    pub blocks: Vec<ManagerBlockDto>,
    pub streaming_tails: Vec<ManagerStreamingTailDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_submitted_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopManagerSubagentResponse {
    pub subagent: ManagerSubagentDto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoverManagerTurnMode {
    Retry,
    Resume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoverManagerTurnRequest {
    pub mode: RecoverManagerTurnMode,
    pub target_block_id: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoverManagerTurnResponse {
    pub conversation_id: i64,
    pub mode: RecoverManagerTurnMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerRecoveryTargetKind {
    TurnError,
    Interrupted,
    UnansweredTurn,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerTurnRecoveryDto {
    pub target_block_id: i64,
    pub kind: ManagerRecoveryTargetKind,
    pub can_resume: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerOwningVmState {
    Running,
    Idle,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerOwningVmDto {
    pub vm_id: String,
    pub state: ManagerOwningVmState,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerHistoryWindowDto {
    #[serde(default)]
    pub has_more_before: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_loaded_block_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest_loaded_block_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerBackgroundTaskDto {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    pub tool_name: String,
    pub command: String,
    pub full_command: String,
    pub started_at_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerConversationResponse {
    pub conversations: Vec<ManagerConversationDto>,
    pub active_conversation: Option<ManagerConversationDto>,
    pub blocks: Vec<ManagerBlockDto>,
    #[serde(flatten)]
    pub history: ManagerHistoryWindowDto,
    pub streaming_tails: Vec<ManagerStreamingTailDto>,
    pub queued_messages: Vec<ManagerQueuedMessageDto>,
    pub queued_parked_by_stop: bool,
    pub settings: Option<ManagerConversationSettingsDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_project_settings: Option<ManagerConversationSettingsDto>,
    pub is_running: bool,
    #[serde(default)]
    pub has_background_work: bool,
    #[serde(default)]
    pub background_tasks: Vec<ManagerBackgroundTaskDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_status: Option<ManagerRunStatusDto>,
    #[serde(default)]
    pub subagents: Vec<ManagerSubagentDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<ManagerTurnRecoveryDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owning_vm: Option<ManagerOwningVmDto>,
    #[serde(default)]
    pub available_commands: Vec<SlashCommandDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<crate::llm::SessionContextUsageDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_spend: Option<crate::llm::SessionSpendDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerBlocksPageResponse {
    pub conversation_id: i64,
    pub blocks: Vec<ManagerBlockDto>,
    #[serde(default)]
    pub has_more_before: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_loaded_block_id: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerTailDeltaDto {
    #[serde(default)]
    pub reset_required: bool,
    pub blocks: Vec<ManagerBlockDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub updated_blocks: Vec<ManagerBlockDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_block_ids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest_loaded_block_id: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerBlocksTailResponse {
    pub conversation_id: i64,
    #[serde(flatten)]
    pub delta: ManagerTailDeltaDto,
    #[serde(default)]
    pub conversations: Vec<ManagerConversationDto>,
    pub active_conversation: Option<ManagerConversationDto>,
    pub streaming_tails: Vec<ManagerStreamingTailDto>,
    pub queued_messages: Vec<ManagerQueuedMessageDto>,
    pub queued_parked_by_stop: bool,
    pub settings: Option<ManagerConversationSettingsDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_project_settings: Option<ManagerConversationSettingsDto>,
    pub is_running: bool,
    #[serde(default)]
    pub has_background_work: bool,
    #[serde(default)]
    pub background_tasks: Vec<ManagerBackgroundTaskDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_status: Option<ManagerRunStatusDto>,
    #[serde(default)]
    pub subagents: Vec<ManagerSubagentDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<ManagerTurnRecoveryDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owning_vm: Option<ManagerOwningVmDto>,
    #[serde(default)]
    pub available_commands: Vec<SlashCommandDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<crate::llm::SessionContextUsageDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_spend: Option<crate::llm::SessionSpendDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerAttachmentUploadResponse {
    pub id: String,
    pub name: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateManagerConversationRequest {
    #[serde(default)]
    pub harness: Option<HarnessId>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffortLevel>,
    #[serde(default)]
    pub worktree_id: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub create_worktree: bool,
    #[serde(default)]
    pub in_tree: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateManagerConversationResponse {
    pub conversation: ManagerConversationDto,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateSessionWorktreeRequest {
    #[serde(default)]
    pub worktree_id: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub create_worktree: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateSessionWorktreeResponse {
    pub conversation: ManagerConversationDto,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageDeliveryMode {
    #[default]
    Queue,
    Steer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendManagerMessageRequest {
    #[serde(default)]
    pub conversation_id: Option<i64>,
    pub content: String,
    #[serde(default)]
    pub attachment_ids: Vec<String>,
    #[serde(default)]
    pub harness: Option<HarnessId>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffortLevel>,
    #[serde(default)]
    pub delivery_mode: MessageDeliveryMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_revision: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendManagerMessageResponse {
    pub conversation_id: i64,
    pub block_id: i64,
    pub queued: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared_draft_revision: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendSlashCommandRequest {
    #[serde(default)]
    pub conversation_id: Option<i64>,
    pub name: String,
    #[serde(default)]
    pub args: String,
    #[serde(default)]
    pub harness: Option<HarnessId>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffortLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendSlashCommandResponse {
    pub conversation: ManagerConversationDto,
    pub command_block_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ForkManagerContinuationKind {
    Rerun {
        up_to_block_id: i64,
    },
    Edit {
        #[serde(default)]
        up_to_block_id: Option<i64>,
        content: String,
    },
    NewThread {
        #[serde(default)]
        up_to_block_id: Option<i64>,
        #[serde(default)]
        content: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkManagerContinuationRequest {
    #[serde(flatten)]
    pub kind: ForkManagerContinuationKind,
    #[serde(default)]
    pub harness: Option<HarnessId>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffortLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkManagerConversationResponse {
    pub conversation: ManagerConversationDto,
    pub appended_block_ids: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopManagerConversationResponse {
    pub demoted_messages: Vec<String>,
    #[serde(default)]
    pub demoted_attachments: Vec<ManagerAttachmentUploadResponse>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerTransferModeWire {
    Move,
    Fork,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferManagerConversationRequest {
    pub target_project_id: String,
    pub mode: ManagerTransferModeWire,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferManagerConversationResponse {
    pub conversation: ManagerConversationDto,
    #[serde(default)]
    pub demoted_messages: Vec<String>,
    #[serde(default)]
    pub demoted_attachments: Vec<ManagerAttachmentUploadResponse>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerHarnessDto {
    pub id: HarnessId,
    pub display_name: String,
    pub short_label: String,
    #[serde(default)]
    pub vendor: Option<String>,
    pub package_name: String,
    pub accent_css_var: String,
    pub nonfree: bool,
    pub allowed: bool,
    #[serde(default)]
    pub commands: Vec<SlashCommandDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerModelDto {
    pub id: String,
    pub name: String,
    pub harness: HarnessId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default)]
    pub context: Option<String>,
    pub default_effort: ReasoningEffortLevel,
    pub supported_efforts: Vec<ReasoningEffortLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisabledCatalogModelDto {
    pub harness: HarnessId,
    pub id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelDiscoveryStage {
    Preparing,
    BuildingVm,
    LaunchingVm,
    WaitingForAgent,
    FetchingModels,
    #[serde(other)]
    Unknown,
}

impl ModelDiscoveryStage {
    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Preparing => 1,
            Self::BuildingVm => 2,
            Self::LaunchingVm => 3,
            Self::WaitingForAgent => 4,
            Self::FetchingModels => 5,
        }
    }

    #[must_use]
    pub const fn progress_bps(self) -> Option<u16> {
        match self {
            Self::Unknown => None,
            Self::Preparing => Some(1_000),
            Self::BuildingVm => Some(1_400),
            Self::LaunchingVm => Some(7_400),
            Self::WaitingForAgent => Some(8_600),
            Self::FetchingModels => Some(9_200),
        }
    }

    #[must_use]
    pub fn building_vm_progress_bps(sub_bps: u16) -> u16 {
        ManagerRunStage::building_vm_progress_bps(sub_bps)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDiscoveryStatusDto {
    pub stage: ModelDiscoveryStage,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub harnesses: Vec<HarnessId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nix: Option<ManagerNixProgressDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_bps: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerCatalogResponse {
    pub harnesses: Vec<ManagerHarnessDto>,
    pub models: Vec<ManagerModelDto>,
    #[serde(default)]
    pub discovering_harnesses: Vec<HarnessId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub discovery_statuses: Vec<ModelDiscoveryStatusDto>,
    #[serde(default)]
    pub enforce_allowlist: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_models: Vec<DisabledCatalogModelDto>,
}

impl ManagerCatalogResponse {
    #[must_use]
    pub fn is_model_disabled(&self, harness: &HarnessId, model_id: &str) -> bool {
        self.disabled_models
            .iter()
            .any(|entry| entry.harness == *harness && entry.id == model_id)
    }

    #[must_use]
    pub fn discovery_status_for(&self, harness: &HarnessId) -> Option<&ModelDiscoveryStatusDto> {
        self.discovery_statuses
            .iter()
            .find(|entry| entry.harnesses.contains(harness))
    }

    #[must_use]
    pub fn active_discovery_status(&self) -> Option<&ModelDiscoveryStatusDto> {
        self.discovery_statuses.first()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CUSTOM_MODEL_DEFAULT_EFFORT, CUSTOM_MODEL_FALLBACK_EFFORTS, MAX_CONVERSATION_TITLE_CHARS,
        MAX_CUSTOM_MODEL_SLUG_LEN, ManagerBackgroundTaskDto, ManagerBlockPayloadDto,
        ManagerConversationDto, ManagerConversationResponse, ManagerInjectedContextItemDto,
        ManagerInjectedItemKind, ManagerOwningVmDto, ManagerOwningVmState,
        ManagerRecoveryTargetKind, ManagerSkillInjectionPhase, ManagerTurnRecoveryDto,
        MessageDeliveryMode, ReasoningEffortLevel, RecoverManagerTurnMode,
        RecoverManagerTurnRequest, RecoverManagerTurnResponse, RegenerateManagerTitleResponse,
        RenameManagerConversationRequest, RenameManagerConversationResponse,
        SendManagerMessageRequest, SendSlashCommandRequest, SendSlashCommandResponse,
        SlashCommandDescriptor, TitleRejection, is_valid_custom_model_slug,
        normalize_auto_conversation_title, normalize_custom_model_slug,
        normalize_manual_conversation_title, normalize_slash_command_name,
    };

    #[test]
    fn custom_model_slug_validation_and_normalization_rules() {
        assert!(CUSTOM_MODEL_FALLBACK_EFFORTS.contains(&CUSTOM_MODEL_DEFAULT_EFFORT));

        let max_len = "a".repeat(MAX_CUSTOM_MODEL_SLUG_LEN);
        for valid in [
            "deepseek/deepseek-v4.1-flash-1214",
            "openai/gpt-5:free",
            "claude-opus-4-6[1m]",
            "anthropic.claude-3-5-sonnet-20241022-v2:0",
            max_len.as_str(),
        ] {
            assert!(is_valid_custom_model_slug(valid), "expected valid: {valid}");
            assert_eq!(normalize_custom_model_slug(valid), Some(valid));
        }

        assert_eq!(
            normalize_custom_model_slug("  deepseek/deepseek-v4.1-flash-1214  "),
            Some("deepseek/deepseek-v4.1-flash-1214")
        );
        assert!(!is_valid_custom_model_slug(" leading-space"));

        let over_len = "a".repeat(MAX_CUSTOM_MODEL_SLUG_LEN + 1);
        for invalid in [
            "",
            "   ",
            "-",
            "-m",
            "--system-prompt",
            "  --model",
            "deep seek/model",
            "model\tname",
            "model\nname",
            "model\rname",
            "model\0name",
            "model\x1bname",
            over_len.as_str(),
        ] {
            assert!(
                !is_valid_custom_model_slug(invalid),
                "expected invalid: {invalid:?}"
            );
            assert_eq!(
                normalize_custom_model_slug(invalid),
                None,
                "expected normalized None: {invalid:?}"
            );
        }
    }

    #[test]
    fn conversation_response_defaults_has_background_work_to_false() -> Result<(), serde_json::Error>
    {
        let json = r#"{
            "conversations": [],
            "active_conversation": null,
            "blocks": [],
            "streaming_tails": [],
            "queued_messages": [],
            "queued_parked_by_stop": false,
            "settings": null,
            "is_running": false
        }"#;
        let parsed: ManagerConversationResponse = serde_json::from_str(json)?;
        assert!(!parsed.is_running);
        assert!(!parsed.has_background_work);
        assert!(parsed.background_tasks.is_empty());
        assert!(parsed.latest_project_settings.is_none());
        assert!(parsed.subagents.is_empty());
        assert_eq!(parsed.recovery, None);
        assert!(parsed.owning_vm.is_none());

        let mut active = parsed;
        active.has_background_work = true;
        active.background_tasks = vec![ManagerBackgroundTaskDto {
            id: String::from("bg-task-1"),
            call_id: Some(String::from("call-1")),
            tool_name: String::from("Bash"),
            command: String::from("cargo test"),
            full_command: String::from("cargo test --workspace"),
            started_at_ms: 1_700_000_000_000,
        }];
        active.recovery = Some(ManagerTurnRecoveryDto {
            target_block_id: 14,
            kind: ManagerRecoveryTargetKind::TurnError,
            can_resume: true,
        });
        active.owning_vm = Some(ManagerOwningVmDto {
            vm_id: String::from("vm-owner-1"),
            state: ManagerOwningVmState::Running,
        });
        let serialized = serde_json::to_string(&active)?;
        let round_tripped: ManagerConversationResponse = serde_json::from_str(&serialized)?;
        assert!(!round_tripped.is_running);
        assert!(round_tripped.has_background_work);
        assert_eq!(round_tripped.background_tasks, active.background_tasks);
        assert!(round_tripped.latest_project_settings.is_none());
        assert!(round_tripped.subagents.is_empty());
        assert_eq!(round_tripped.recovery, active.recovery);
        assert_eq!(
            round_tripped.owning_vm,
            Some(ManagerOwningVmDto {
                vm_id: String::from("vm-owner-1"),
                state: ManagerOwningVmState::Running,
            })
        );
        Ok(())
    }

    #[test]
    fn recover_turn_request_and_response_round_trip_snake_case() -> Result<(), serde_json::Error> {
        let retry_req = RecoverManagerTurnRequest {
            mode: RecoverManagerTurnMode::Retry,
            target_block_id: 14,
        };
        assert_eq!(
            serde_json::to_string(&retry_req)?,
            r#"{"mode":"retry","target_block_id":14}"#
        );
        let resume_req = RecoverManagerTurnRequest {
            mode: RecoverManagerTurnMode::Resume,
            target_block_id: 19,
        };
        assert_eq!(
            serde_json::to_string(&resume_req)?,
            r#"{"mode":"resume","target_block_id":19}"#
        );
        let parsed: RecoverManagerTurnRequest =
            serde_json::from_str(r#"{"mode":"resume","target_block_id":19}"#)?;
        assert_eq!(parsed, resume_req);

        let resp = RecoverManagerTurnResponse {
            conversation_id: 42,
            mode: RecoverManagerTurnMode::Retry,
        };
        let encoded = serde_json::to_string(&resp)?;
        let decoded: RecoverManagerTurnResponse = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, resp);
        Ok(())
    }

    #[test]
    fn reasoning_effort_as_str_matches_serde_wire_spelling() -> Result<(), serde_json::Error> {
        for &effort in ReasoningEffortLevel::ALL {
            assert_eq!(
                serde_json::to_value(effort)?,
                serde_json::Value::String(effort.as_str().to_owned())
            );
        }
        assert_eq!(
            serde_json::to_value(ReasoningEffortLevel::Unknown)?,
            serde_json::Value::String(ReasoningEffortLevel::Unknown.as_str().to_owned())
        );
        Ok(())
    }

    #[test]
    fn conversation_dto_deserializes_legacy_json_without_summary_fields()
    -> Result<(), serde_json::Error> {
        let legacy = r#"{"id":7,"project_id":"proj-1","parent_id":null,"inherited_block_count":0,"last_processed_block_id":12,"created_at":1700000000000}"#;
        let parsed: ManagerConversationDto = serde_json::from_str(legacy)?;
        assert!(parsed.id == 7 && !parsed.board_notifications_enabled && parsed.title.is_none());
        assert!(parsed.preview.is_empty() && parsed.last_activity_at.is_none());
        assert!(!parsed.is_running);

        let enriched = ManagerConversationDto {
            title: Some(String::from("Build chat railbar")),
            preview: String::from("Implemented floating dock"),
            last_activity_at: Some(1_700_000_050_000),
            is_running: true,
            ..parsed
        };
        let encoded = serde_json::to_string(&enriched)?;
        assert_eq!(
            serde_json::from_str::<ManagerConversationDto>(&encoded)?,
            enriched
        );
        Ok(())
    }

    #[test]
    fn conversation_title_normalization_and_wire_dtos() -> Result<(), serde_json::Error> {
        assert_eq!(
            normalize_manual_conversation_title("  \"Release 'v2'\n\tplan\"  "),
            Ok(String::from("\"Release 'v2' plan\""))
        );
        assert_eq!(
            normalize_manual_conversation_title("Fix\u{200B}auth\u{202E}bug\u{FEFF}"),
            Ok(String::from("Fixauthbug"))
        );
        assert_eq!(
            normalize_manual_conversation_title(""),
            Err(TitleRejection::Blank)
        );
        assert_eq!(
            normalize_manual_conversation_title(
                " \u{200B}\u{200C}\u{200D}\u{2060}\u{FEFF}\u{202E}\u{2066} "
            ),
            Err(TitleRejection::Blank)
        );
        let exact_max = "x".repeat(MAX_CONVERSATION_TITLE_CHARS);
        assert_eq!(
            normalize_manual_conversation_title(&exact_max),
            Ok(exact_max.clone())
        );
        let emoji_max = "🚀".repeat(MAX_CONVERSATION_TITLE_CHARS);
        assert_eq!(
            normalize_manual_conversation_title(&emoji_max),
            Ok(emoji_max)
        );
        let over_max = "x".repeat(MAX_CONVERSATION_TITLE_CHARS + 1);
        assert_eq!(
            normalize_manual_conversation_title(&over_max),
            Err(TitleRejection::TooLong {
                max_chars: MAX_CONVERSATION_TITLE_CHARS,
                actual_chars: MAX_CONVERSATION_TITLE_CHARS + 1,
            })
        );

        assert_eq!(
            normalize_auto_conversation_title("  \"Fix   auth\n\tbug\"  "),
            Ok(String::from("Fix auth bug"))
        );
        assert_eq!(
            normalize_auto_conversation_title("### **Title:** `Session timeout fix`"),
            Ok(String::from("Session timeout fix"))
        );
        assert_eq!(
            normalize_auto_conversation_title(
                "Title: \u{201C}Fix \u{2018}quoted\u{2019} bug\u{201D}"
            ),
            Ok(String::from("Fix \u{2018}quoted\u{2019} bug"))
        );
        assert_eq!(
            normalize_auto_conversation_title("#193 chat title support"),
            Ok(String::from("#193 chat title support"))
        );
        assert_eq!(
            normalize_auto_conversation_title("   \n\t\"\"\u{200B}   "),
            Err(TitleRejection::Blank)
        );
        let long_auto = format!("{} extra words past limit", "word ".repeat(30));
        let truncated = normalize_auto_conversation_title(&long_auto);
        assert!(matches!(
            &truncated,
            Ok(title) if title.chars().count() <= MAX_CONVERSATION_TITLE_CHARS && title.ends_with("word")
        ));
        assert_eq!(normalize_auto_conversation_title(&over_max), Ok(exact_max));

        let rename_req = RenameManagerConversationRequest {
            title: String::from("Refactor router"),
        };
        let decoded_req: RenameManagerConversationRequest =
            serde_json::from_str(&serde_json::to_string(&rename_req)?)?;
        assert_eq!(decoded_req, rename_req);

        let rename_resp = RenameManagerConversationResponse {
            conversation_id: 42,
            title: String::from("Refactor router"),
        };
        let decoded_resp: RenameManagerConversationResponse =
            serde_json::from_str(&serde_json::to_string(&rename_resp)?)?;
        assert_eq!(decoded_resp, rename_resp);

        let regen_resp = RegenerateManagerTitleResponse {
            conversation_id: 42,
            title: String::from("Router refactor"),
        };
        let decoded_regen: RegenerateManagerTitleResponse =
            serde_json::from_str(&serde_json::to_string(&regen_resp)?)?;
        assert_eq!(decoded_regen, regen_resp);
        Ok(())
    }

    #[test]
    fn slash_command_name_normalization_and_dto_round_trip() -> Result<(), serde_json::Error> {
        assert_eq!(normalize_slash_command_name("compact"), Some("compact"));
        assert_eq!(normalize_slash_command_name("/compact"), Some("compact"));
        assert_eq!(
            normalize_slash_command_name("  /skill:review-pr  "),
            Some("skill:review-pr")
        );
        for invalid in ["", "   ", "/", " / ", "//compact", "a/b", "foo bar", "a\nb"] {
            assert_eq!(normalize_slash_command_name(invalid), None);
        }

        let desc = SlashCommandDescriptor {
            name: String::from("review"),
            description: String::from("Review uncommitted changes"),
            argument_hint: Some(String::from("[instructions]")),
        };
        let decoded_desc: SlashCommandDescriptor =
            serde_json::from_str(&serde_json::to_string(&desc)?)?;
        assert_eq!(decoded_desc, desc);

        let req = SendSlashCommandRequest {
            conversation_id: Some(9),
            name: String::from("review"),
            args: String::from("focus on auth"),
            harness: None,
            model: None,
            reasoning_effort: None,
        };
        let decoded_req: SendSlashCommandRequest =
            serde_json::from_str(&serde_json::to_string(&req)?)?;
        assert_eq!(decoded_req, req);

        let cmd_block = ManagerBlockPayloadDto::SlashCommand {
            name: String::from("compact"),
            args: String::new(),
            harness: String::from("cc"),
        };
        let decoded_cmd: ManagerBlockPayloadDto =
            serde_json::from_str(&serde_json::to_string(&cmd_block)?)?;
        assert_eq!(decoded_cmd, cmd_block);

        let out_block = ManagerBlockPayloadDto::CommandOutput {
            content: String::from("Context usage: 42%"),
            is_error: false,
        };
        let decoded_out: ManagerBlockPayloadDto =
            serde_json::from_str(&serde_json::to_string(&out_block)?)?;
        assert_eq!(decoded_out, out_block);

        let resp = SendSlashCommandResponse {
            conversation: ManagerConversationDto {
                id: 9,
                project_id: Some(String::from("proj-1")),
                scratch: None,
                parent_id: None,
                inherited_block_count: 0,
                last_processed_block_id: 0,
                created_at: 100,
                board_notifications_enabled: false,
                title: None,
                preview: String::new(),
                last_activity_at: None,
                is_running: false,
                worktree_id: None,
                worktree_branch: None,
                checkout_mode: super::ConversationCheckoutMode::Worktree,
                checkout_pruned: false,
                task_id: None,
                task_key: None,
                imported_origin: None,
            },
            command_block_id: 12,
        };
        let decoded_resp: SendSlashCommandResponse =
            serde_json::from_str(&serde_json::to_string(&resp)?)?;
        assert_eq!(decoded_resp, resp);
        Ok(())
    }

    #[test]
    fn send_message_request_defaults_delivery_mode_to_queue_and_round_trips_steer()
    -> Result<(), serde_json::Error> {
        let legacy: SendManagerMessageRequest =
            serde_json::from_str(r#"{"conversation_id":4,"content":"hello"}"#)?;
        assert_eq!(legacy.delivery_mode, MessageDeliveryMode::Queue);

        let steer_req = SendManagerMessageRequest {
            conversation_id: Some(4),
            content: String::from("steer now"),
            attachment_ids: Vec::new(),
            harness: None,
            model: None,
            reasoning_effort: None,
            delivery_mode: MessageDeliveryMode::Steer,
            draft_target_id: Some(String::from("new")),
            draft_revision: Some(3),
        };
        let encoded = serde_json::to_string(&steer_req)?;
        assert!(encoded.contains(r#""delivery_mode":"steer""#));
        let decoded: SendManagerMessageRequest = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, steer_req);
        Ok(())
    }

    #[test]
    fn progressive_tool_label_conjugates_running_action_verbs() {
        assert_eq!(
            super::progressive_tool_label("Submitted result"),
            "Submitting result"
        );
        assert_eq!(
            super::progressive_tool_label("Edited lib.rs"),
            "Editing lib.rs"
        );
        assert_eq!(
            super::progressive_tool_label("Spawned researcher"),
            "Spawning researcher"
        );
        assert_eq!(
            super::progressive_tool_label("Read public/flake.nix"),
            "Reading public/flake.nix"
        );
        assert_eq!(
            super::progressive_tool_label("Glob *.nix in crates"),
            "Globbing *.nix in crates"
        );
        assert_eq!(
            super::progressive_tool_label("Grep Foo in src"),
            "Searching Foo in src"
        );
        assert_eq!(super::progressive_tool_label("List src"), "Listing src");
        assert_eq!(
            super::progressive_tool_label("Git status (sub-repo)"),
            "Checking git status (sub-repo)"
        );
        assert_eq!(
            super::progressive_tool_label("Git diff (main, crates/server)"),
            "Checking git diff (main, crates/server)"
        );
        assert_eq!(super::progressive_tool_label("Search"), "Searching");
        assert_eq!(super::progressive_tool_label("cargo test"), "cargo test");
        assert_eq!(
            super::progressive_tool_label("Check board overview"),
            "Checking board overview"
        );
    }

    #[test]
    fn progressive_tool_label_for_kind_preserves_web_queries_and_commands() {
        use super::ManagerToolKind;

        assert_eq!(
            super::progressive_tool_label_for_kind(ManagerToolKind::Web, "Git worktree prune docs"),
            "Git worktree prune docs"
        );
        assert_eq!(
            super::progressive_tool_label_for_kind(
                ManagerToolKind::Web,
                "List of Rust async runtimes"
            ),
            "List of Rust async runtimes"
        );
        assert_eq!(
            super::progressive_tool_label_for_kind(ManagerToolKind::Web, "Read the Rust book"),
            "Read the Rust book"
        );
        assert_eq!(
            super::progressive_tool_label_for_kind(ManagerToolKind::Web, "Web search rust 2024"),
            "Searching web rust 2024"
        );
        assert_eq!(
            super::progressive_tool_label_for_kind(
                ManagerToolKind::Web,
                "Fetch https://example.com"
            ),
            "Fetching https://example.com"
        );
        assert_eq!(
            super::progressive_tool_label_for_kind(ManagerToolKind::Command, "Git worktree prune"),
            "Git worktree prune"
        );
        assert_eq!(
            super::progressive_tool_label_for_kind(ManagerToolKind::Command, "List /tmp"),
            "List /tmp"
        );
        assert_eq!(
            super::progressive_tool_label_for_kind(
                ManagerToolKind::BoardRead,
                "Check board overview"
            ),
            "Checking board overview"
        );
        assert_eq!(
            super::progressive_tool_label_for_kind(ManagerToolKind::BoardRead, "Read task #12"),
            "Reading task #12"
        );
    }

    #[test]
    fn system_prompt_and_skill_injection_dtos_round_trip_and_handle_unknown_variants()
    -> Result<(), serde_json::Error> {
        let sys_block = ManagerBlockPayloadDto::SystemPrompt {
            content: String::from("You are the session manager."),
        };
        let encoded_sys = serde_json::to_string(&sys_block)?;
        assert!(encoded_sys.contains(r#""type":"system_prompt""#));
        let decoded_sys: ManagerBlockPayloadDto = serde_json::from_str(&encoded_sys)?;
        assert_eq!(decoded_sys, sys_block);

        let inj_block = ManagerBlockPayloadDto::SkillInjection {
            phase: ManagerSkillInjectionPhase::SubagentStart,
            items: vec![
                ManagerInjectedContextItemDto {
                    id: String::from("review-protocol"),
                    title: String::from("Review Protocol"),
                    kind: ManagerInjectedItemKind::ReviewProtocol,
                    content: String::from("Verify claims on real code."),
                },
                ManagerInjectedContextItemDto {
                    id: String::from("architecture-correctness"),
                    title: String::from("Architecture & Correctness"),
                    kind: ManagerInjectedItemKind::ReviewLens,
                    content: String::from("Check layer boundaries."),
                },
                ManagerInjectedContextItemDto {
                    id: String::from("writing-rust"),
                    title: String::from("Writing Rust"),
                    kind: ManagerInjectedItemKind::Skill,
                    content: String::from("Prefer iterators."),
                },
                ManagerInjectedContextItemDto {
                    id: String::from("gemini-neon"),
                    title: String::from("gemini-neon"),
                    kind: ManagerInjectedItemKind::ModelGuidance,
                    content: String::from("Keep edits concise."),
                },
            ],
        };
        let encoded_inj = serde_json::to_string(&inj_block)?;
        assert!(encoded_inj.contains(r#""type":"skill_injection""#));
        assert!(encoded_inj.contains(r#""phase":"subagent_start""#));
        assert!(encoded_inj.contains(r#""kind":"review_protocol""#));
        assert!(encoded_inj.contains(r#""kind":"review_lens""#));
        assert!(encoded_inj.contains(r#""kind":"skill""#));
        assert!(encoded_inj.contains(r#""kind":"model_guidance""#));
        let decoded_inj: ManagerBlockPayloadDto = serde_json::from_str(&encoded_inj)?;
        assert_eq!(decoded_inj, inj_block);

        let unknown_phase: ManagerSkillInjectionPhase = serde_json::from_str(r#""future_phase""#)?;
        assert_eq!(unknown_phase, ManagerSkillInjectionPhase::Unknown);
        let unknown_kind: ManagerInjectedItemKind = serde_json::from_str(r#""future_kind""#)?;
        assert_eq!(unknown_kind, ManagerInjectedItemKind::Unknown);

        let notice_block = ManagerBlockPayloadDto::SystemNotice {
            category: super::ManagerSystemNoticeCategory::VmRescue,
            source: String::from("PreInvocation hook"),
            content: String::from(
                "The host was about to run out of memory, so this VM stopped rustc.",
            ),
        };
        let encoded_notice = serde_json::to_string(&notice_block)?;
        assert!(encoded_notice.contains(r#""type":"system_notice""#));
        assert!(encoded_notice.contains(r#""category":"vm_rescue""#));
        let decoded_notice: ManagerBlockPayloadDto = serde_json::from_str(&encoded_notice)?;
        assert_eq!(decoded_notice, notice_block);

        let unknown_cat: super::ManagerSystemNoticeCategory =
            serde_json::from_str(r#""future_notice""#)?;
        assert_eq!(unknown_cat, super::ManagerSystemNoticeCategory::Unknown);
        Ok(())
    }

    #[test]
    fn model_discovery_status_dto_round_trips_and_orders_stages()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{
            ManagerCatalogResponse, ManagerNixProgressDto, ModelDiscoveryStage,
            ModelDiscoveryStatusDto,
        };
        use crate::HarnessId;

        let cc = HarnessId::parse("cc")?;
        let pi = HarnessId::parse("pi")?;
        assert!(ModelDiscoveryStage::Unknown.rank() < ModelDiscoveryStage::Preparing.rank());
        assert!(ModelDiscoveryStage::Preparing.rank() < ModelDiscoveryStage::BuildingVm.rank());
        assert!(ModelDiscoveryStage::BuildingVm.rank() < ModelDiscoveryStage::LaunchingVm.rank());
        assert!(
            ModelDiscoveryStage::LaunchingVm.rank() < ModelDiscoveryStage::WaitingForAgent.rank()
        );
        assert!(
            ModelDiscoveryStage::WaitingForAgent.rank()
                < ModelDiscoveryStage::FetchingModels.rank()
        );

        let status = ModelDiscoveryStatusDto {
            stage: ModelDiscoveryStage::BuildingVm,
            harnesses: vec![cc.clone()],
            nix: Some(ManagerNixProgressDto {
                builds_done: 1,
                builds_expected: 3,
                active_derivation: Some(String::from("beamshift-vm")),
                active_phase: Some(String::from("buildPhase")),
                ..ManagerNixProgressDto::default()
            }),
            progress_bps: Some(ModelDiscoveryStage::building_vm_progress_bps(5_000)),
        };
        let encoded = serde_json::to_string(&status)?;
        assert!(encoded.contains(r#""stage":"building_vm""#));
        let decoded: ModelDiscoveryStatusDto = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, status);

        let unknown_stage: ModelDiscoveryStage = serde_json::from_str(r#""future_stage""#)?;
        assert_eq!(unknown_stage, ModelDiscoveryStage::Unknown);
        assert_eq!(unknown_stage.progress_bps(), None);

        let catalog = ManagerCatalogResponse {
            harnesses: Vec::new(),
            models: Vec::new(),
            discovering_harnesses: vec![cc.clone()],
            discovery_statuses: vec![status.clone()],
            enforce_allowlist: false,
            disabled_models: Vec::new(),
        };
        assert_eq!(catalog.discovery_status_for(&cc), Some(&status));
        assert_eq!(catalog.discovery_status_for(&pi), None);
        assert_eq!(catalog.active_discovery_status(), Some(&status));

        let legacy_json = r#"{"harnesses":[],"models":[]}"#;
        let legacy: ManagerCatalogResponse = serde_json::from_str(legacy_json)?;
        assert!(legacy.discovering_harnesses.is_empty());
        assert!(legacy.discovery_statuses.is_empty());
        Ok(())
    }
}
