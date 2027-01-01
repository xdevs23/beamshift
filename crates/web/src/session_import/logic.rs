// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    HarnessConsentEntryDto, HarnessId, ImportedSessionOriginDto, TerminalSessionImportModeWire,
    TerminalSessionSummaryDto,
};

use crate::access::{AccessCtx, ResolvedAccess};
use crate::chat_role::ImportTargetKind;
use crate::url_state::{ChatRouteTarget, UrlState};

const MS_PER_MINUTE: i64 = 60_000;
const MS_PER_HOUR: i64 = 3_600_000;
const MS_PER_DAY: i64 = 86_400_000;
const SHORT_SESSION_ID_MAX_CHARS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct SessionKey {
    pub(crate) harness: HarnessId,
    pub(crate) session_id: String,
}

impl SessionKey {
    #[must_use]
    pub(crate) fn from_summary(summary: &TerminalSessionSummaryDto) -> Self {
        Self {
            harness: summary.harness.clone(),
            session_id: summary.session_id.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecencyBucket {
    Today,
    Earlier,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecencyGroups {
    pub(crate) today: Vec<TerminalSessionSummaryDto>,
    pub(crate) earlier: Vec<TerminalSessionSummaryDto>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ListPaneEmptyState {
    ScanError(String),
    Loading,
    Empty,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrimaryImportCta {
    Importing,
    OpenExisting { conversation_id: i64 },
    ImportAndResume,
    ForkAndResume,
    Unavailable,
}

impl PrimaryImportCta {
    #[must_use]
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Importing => String::from("Importing session…"),
            Self::OpenExisting { conversation_id } => format!("Open chat #{conversation_id}"),
            Self::ImportAndResume => String::from("Import & resume"),
            Self::ForkAndResume => String::from("Fork & resume"),
            Self::Unavailable => String::from("Unavailable"),
        }
    }
}

#[must_use]
pub(crate) fn can_resolved_access_import_target(
    access: &ResolvedAccess,
    project_id: &str,
    target: ImportTargetKind,
) -> bool {
    match target {
        ImportTargetKind::Coding => access.can_project_vm_use(project_id),
        ImportTargetKind::Manager => access.can_project_manager_write(project_id),
    }
}

#[must_use]
pub(crate) fn can_import_for_target(
    access: AccessCtx,
    project_id: &str,
    target: ImportTargetKind,
) -> bool {
    access
        .with_resolved(|resolved| can_resolved_access_import_target(resolved, project_id, target))
        .unwrap_or(false)
}

#[must_use]
pub(crate) const fn import_sheet_title(target: ImportTargetKind) -> &'static str {
    match target {
        ImportTargetKind::Coding => "Import session",
        ImportTargetKind::Manager => "Import into Project Manager",
    }
}

#[must_use]
pub(crate) const fn already_imported_banner_prefix(target: ImportTargetKind) -> &'static str {
    match target {
        ImportTargetKind::Coding => "Already imported into headless chat ",
        ImportTargetKind::Manager => "Already imported into Project Manager chat ",
    }
}

#[must_use]
pub(crate) fn format_import_toast(
    target: ImportTargetKind,
    mode: TerminalSessionImportModeWire,
    conversation_id: i64,
) -> String {
    match (target, mode) {
        (ImportTargetKind::Manager, TerminalSessionImportModeWire::Fork) => {
            format!("Forked CLI session into Project Manager chat #{conversation_id}")
        }
        (ImportTargetKind::Manager, _) => {
            format!("Imported CLI session into Project Manager chat #{conversation_id}")
        }
        (ImportTargetKind::Coding, TerminalSessionImportModeWire::Fork) => {
            format!("Forked terminal session into chat #{conversation_id}")
        }
        (ImportTargetKind::Coding, _) => {
            format!("Imported terminal session into chat #{conversation_id}")
        }
    }
}

pub(crate) fn navigate_url_for_imported_chat(
    current: &mut UrlState,
    target: ImportTargetKind,
    project_id: String,
    conversation_id: i64,
) {
    current.close_sheet();
    match target {
        ImportTargetKind::Manager => {
            current
                .open_project_manager_chat(project_id, ChatRouteTarget::Selected(conversation_id));
        }
        ImportTargetKind::Coding => {
            current.open_project_headless_chat(project_id, Some(conversation_id));
        }
    }
}

#[must_use]
pub(crate) const fn resolve_effective_import_mode(
    resumed_in_other_kind: bool,
    supports_fork: bool,
    requested: TerminalSessionImportModeWire,
) -> Option<TerminalSessionImportModeWire> {
    if resumed_in_other_kind {
        if supports_fork {
            return Some(TerminalSessionImportModeWire::Fork);
        }
        return None;
    }
    if supports_fork {
        Some(requested)
    } else {
        Some(TerminalSessionImportModeWire::Resume)
    }
}

#[must_use]
pub(crate) fn resolve_list_pane_empty_state(
    loading: bool,
    scan_error: Option<&str>,
) -> ListPaneEmptyState {
    if let Some(err) = scan_error.map(str::trim).filter(|msg| !msg.is_empty()) {
        return ListPaneEmptyState::ScanError(err.to_owned());
    }
    if loading {
        ListPaneEmptyState::Loading
    } else {
        ListPaneEmptyState::Empty
    }
}

#[must_use]
pub(crate) const fn import_mode_hint(mode: TerminalSessionImportModeWire) -> &'static str {
    match mode {
        TerminalSessionImportModeWire::Fork => {
            "Branches a new session ID. Original stays untouched."
        }
        TerminalSessionImportModeWire::Resume | TerminalSessionImportModeWire::Unknown => {
            "Continues this session ID (exit any terminal using it first)"
        }
    }
}

#[must_use]
pub(crate) fn primary_import_cta(
    session: &TerminalSessionSummaryDto,
    mode: TerminalSessionImportModeWire,
    importing: bool,
) -> PrimaryImportCta {
    if importing {
        return PrimaryImportCta::Importing;
    }
    if let Some(conversation_id) = session.imported_conversation_id {
        return PrimaryImportCta::OpenExisting { conversation_id };
    }
    let Some(effective) =
        resolve_effective_import_mode(session.resumed_in_other_kind, session.supports_fork, mode)
    else {
        return PrimaryImportCta::Unavailable;
    };
    match effective {
        TerminalSessionImportModeWire::Fork => PrimaryImportCta::ForkAndResume,
        TerminalSessionImportModeWire::Resume | TerminalSessionImportModeWire::Unknown => {
            PrimaryImportCta::ImportAndResume
        }
    }
}

#[must_use]
pub(crate) fn session_display_title(session: &TerminalSessionSummaryDto) -> &str {
    session
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or("Untitled session")
}

#[must_use]
pub(crate) fn short_session_id(session_id: &str) -> String {
    let trimmed = session_id.trim();
    if trimmed.chars().count() <= SHORT_SESSION_ID_MAX_CHARS {
        return trimmed.to_owned();
    }
    let prefix: String = trimmed.chars().take(12).collect();
    format!("{prefix}…")
}

#[must_use]
pub(crate) fn format_imported_origin_banner(origin: &ImportedSessionOriginDto) -> String {
    let verb = match origin.mode {
        TerminalSessionImportModeWire::Fork => "Forked from",
        TerminalSessionImportModeWire::Resume | TerminalSessionImportModeWire::Unknown => {
            "Imported from"
        }
    };
    let short_id = short_session_id(&origin.source_session_id);
    if origin.history_truncated {
        if origin.imported_turn_count > 0 {
            format!(
                "{verb} {} · {short_id} · Showing recent {} turns · full context resumes in harness",
                origin.harness_label, origin.imported_turn_count
            )
        } else {
            format!(
                "{verb} {} · {short_id} · Showing recent turns · full context resumes in harness",
                origin.harness_label
            )
        }
    } else {
        format!("{verb} {} · {short_id}", origin.harness_label)
    }
}

#[must_use]
pub(crate) fn format_turn_count_header(turn_count: u32, bounded: bool) -> String {
    if bounded {
        format!("{turn_count}+ recent turns")
    } else if turn_count == 1 {
        String::from("1 recent turn")
    } else {
        format!("{turn_count} recent turns")
    }
}

#[must_use]
pub(crate) fn classify_recency(
    updated_at_ms: Option<i64>,
    start_of_today_ms: i64,
) -> RecencyBucket {
    match updated_at_ms {
        Some(ts) if ts >= start_of_today_ms => RecencyBucket::Today,
        _ => RecencyBucket::Earlier,
    }
}

#[must_use]
pub(crate) fn filter_sessions(
    sessions: &[TerminalSessionSummaryDto],
    harness_filter: Option<&HarnessId>,
    query: &str,
) -> Vec<TerminalSessionSummaryDto> {
    let needle = query.trim().to_ascii_lowercase();
    sessions
        .iter()
        .filter(|session| {
            if let Some(filter) = harness_filter
                && session.harness != *filter
            {
                return false;
            }
            if needle.is_empty() {
                return true;
            }
            session_matches_query(session, &needle)
        })
        .cloned()
        .collect()
}

fn session_matches_query(session: &TerminalSessionSummaryDto, needle_lower: &str) -> bool {
    let opt_match = |value: Option<&str>| {
        value.is_some_and(|text| text.to_ascii_lowercase().contains(needle_lower))
    };
    session
        .session_id
        .to_ascii_lowercase()
        .contains(needle_lower)
        || session
            .harness
            .as_str()
            .to_ascii_lowercase()
            .contains(needle_lower)
        || session
            .harness_label
            .to_ascii_lowercase()
            .contains(needle_lower)
        || opt_match(session.title.as_deref())
        || opt_match(session.git_branch.as_deref())
        || opt_match(session.model.as_deref())
}

#[must_use]
pub(crate) fn group_sessions_by_recency(
    sessions: &[TerminalSessionSummaryDto],
    start_of_today_ms: i64,
) -> RecencyGroups {
    let mut today = Vec::new();
    let mut earlier = Vec::new();
    for session in sessions {
        match classify_recency(session.updated_at_ms, start_of_today_ms) {
            RecencyBucket::Today => today.push(session.clone()),
            RecencyBucket::Earlier => earlier.push(session.clone()),
        }
    }
    RecencyGroups { today, earlier }
}

#[must_use]
pub(crate) fn format_relative_age(updated_at_ms: Option<i64>, now_ms: i64) -> Option<String> {
    let ts = updated_at_ms?;
    let delta = now_ms.saturating_sub(ts);
    if delta < MS_PER_MINUTE {
        return Some(String::from("now"));
    }
    if delta < MS_PER_HOUR {
        return Some(format!("{}m", delta / MS_PER_MINUTE));
    }
    if delta < MS_PER_DAY {
        return Some(format!("{}h", delta / MS_PER_HOUR));
    }
    let days = delta / MS_PER_DAY;
    if days == 1 {
        Some(String::from("Yesterday"))
    } else {
        Some(format!("{days}d"))
    }
}

#[must_use]
pub(crate) fn format_updated_phrase(updated_at_ms: Option<i64>, now_ms: i64) -> Option<String> {
    let age = format_relative_age(updated_at_ms, now_ms)?;
    Some(match age.as_str() {
        "now" => String::from("Updated just now"),
        "Yesterday" => String::from("Updated yesterday"),
        _ => format!("Updated {age} ago"),
    })
}

#[must_use]
pub(crate) fn available_harness_tabs(
    registered: &[HarnessConsentEntryDto],
    sessions: &[TerminalSessionSummaryDto],
) -> Vec<(HarnessId, String)> {
    let mut tabs: Vec<(HarnessId, String)> = registered
        .iter()
        .map(|entry| (entry.harness.clone(), entry.short_label.clone()))
        .collect();
    for session in sessions {
        if !tabs
            .iter()
            .any(|(existing, _)| existing == &session.harness)
        {
            tabs.push((session.harness.clone(), session.harness_label.clone()));
        }
    }
    tabs
}

#[must_use]
pub(crate) fn reconcile_harness_filter(
    current: Option<&HarnessId>,
    tabs: &[(HarnessId, String)],
) -> Option<HarnessId> {
    let active = current?;
    tabs.iter()
        .any(|(id, _)| id == active)
        .then(|| active.clone())
}

#[must_use]
pub(crate) fn finite_f64_to_i64(value: f64) -> Option<i64> {
    if !value.is_finite() {
        return None;
    }
    let truncated = value.trunc();
    if truncated == 0.0 {
        return Some(0);
    }
    let negative = truncated.is_sign_negative();
    let abs_bits = truncated.abs().to_bits();
    let biased_exp = u16::try_from((abs_bits >> 52) & 0x7ff).ok()?;
    let exponent = i32::from(biased_exp) - 1023;
    if !(0..=62).contains(&exponent) {
        return None;
    }
    let significand = (abs_bits & ((1_u64 << 52) - 1)) | (1_u64 << 52);
    let magnitude = if exponent >= 52 {
        let shift = u32::try_from(exponent - 52).ok()?;
        significand.checked_shl(shift)?
    } else {
        let shift = u32::try_from(52 - exponent).ok()?;
        significand >> shift
    };
    let signed = i64::try_from(magnitude).ok()?;
    if negative {
        signed.checked_neg()
    } else {
        Some(signed)
    }
}
