// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    HarnessConsentEntryDto, HarnessId, ImportedSessionOriginDto, TerminalSessionImportModeWire,
    TerminalSessionSummaryDto,
};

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
}

impl PrimaryImportCta {
    #[must_use]
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Importing => String::from("Importing session…"),
            Self::OpenExisting { conversation_id } => format!("Open chat #{conversation_id}"),
            Self::ImportAndResume => String::from("Import & resume"),
            Self::ForkAndResume => String::from("Fork & resume"),
        }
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
            "Branches a new session ID; original stays untouched"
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
    match mode {
        TerminalSessionImportModeWire::Fork if session.supports_fork => {
            PrimaryImportCta::ForkAndResume
        }
        _ => PrimaryImportCta::ImportAndResume,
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

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        HarnessConsentEntryDto, HarnessId, ImportedSessionOriginDto, TerminalSessionImportModeWire,
        TerminalSessionOriginWire, TerminalSessionSummaryDto,
    };

    use super::{
        ListPaneEmptyState, PrimaryImportCta, available_harness_tabs, filter_sessions,
        finite_f64_to_i64, format_imported_origin_banner, format_relative_age,
        format_turn_count_header, group_sessions_by_recency, import_mode_hint, primary_import_cta,
        reconcile_harness_filter, resolve_list_pane_empty_state, session_display_title,
    };

    fn make_session(
        harness: &str,
        label: &str,
        id: &str,
        title: Option<&str>,
        branch: Option<&str>,
        updated_at_ms: Option<i64>,
        imported_conversation_id: Option<i64>,
    ) -> Result<TerminalSessionSummaryDto, beamshift_contracts::InvalidHarnessId> {
        Ok(TerminalSessionSummaryDto {
            harness: HarnessId::parse(harness)?,
            harness_label: label.to_owned(),
            session_id: id.to_owned(),
            title: title.map(str::to_owned),
            model: Some(String::from("model-1")),
            git_branch: branch.map(str::to_owned),
            cwd: Some(String::from("/repo")),
            updated_at_ms,
            turn_count: 8,
            origin: TerminalSessionOriginWire::HostStore,
            imported_conversation_id,
            supports_fork: true,
        })
    }

    #[test]
    fn groups_sessions_into_today_and_earlier_honestly()
    -> Result<(), beamshift_contracts::InvalidHarnessId> {
        let start_of_today = 1_700_000_000_000_i64;
        let s1 = make_session(
            "agy",
            "AGY",
            "agy-1",
            Some("Recent task"),
            Some("main"),
            Some(start_of_today + 60_000),
            None,
        )?;
        let s2 = make_session(
            "pi",
            "Pi",
            "pi-1",
            Some("Old task"),
            Some("feat/wal"),
            Some(start_of_today - 60_000),
            None,
        )?;
        let s3 = make_session("cc", "CC", "cc-unknown-ts", Some("No ts"), None, None, None)?;
        let groups = group_sessions_by_recency(&[s1, s2, s3], start_of_today);
        assert_eq!(groups.today.len(), 1);
        assert_eq!(groups.today[0].session_id, "agy-1");
        assert_eq!(groups.earlier.len(), 2);
        assert_eq!(groups.earlier[0].session_id, "pi-1");
        assert_eq!(groups.earlier[1].session_id, "cc-unknown-ts");
        Ok(())
    }

    #[test]
    fn filters_by_harness_id_and_resets_when_filtered_harness_disappears()
    -> Result<(), beamshift_contracts::InvalidHarnessId> {
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let pi = HarnessId::parse("pi")?;
        let s1 = make_session(
            "cc",
            "CC",
            "cc-81f02a4b",
            Some("Refactor CSS primitives"),
            Some("feat/design-system"),
            Some(1_000),
            None,
        )?;
        let s2 = make_session(
            "agy",
            "AGY",
            "agy-9b14c2e0",
            None,
            Some("feat/scoped-perms"),
            Some(2_000),
            None,
        )?;
        let all = [s1, s2];

        assert_eq!(filter_sessions(&all, Some(&cc), "").len(), 1);
        assert_eq!(filter_sessions(&all, None, "scoped-perms").len(), 1);
        assert_eq!(filter_sessions(&all, None, "cc-81f0").len(), 1);
        assert!(filter_sessions(&all, Some(&cc), "scoped-perms").is_empty());
        assert_eq!(session_display_title(&all[1]), "Untitled session");

        let registered = vec![HarnessConsentEntryDto {
            harness: cc.clone(),
            allowed: true,
            nonfree: false,
            display_name: String::from("Claude Code"),
            short_label: String::from("CC"),
            vendor: None,
            package_name: String::from("claude-code"),
            accent_css_var: String::from("--brand"),
            updated_at: None,
        }];
        let tabs = available_harness_tabs(&registered, &all);
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].0, cc);
        assert_eq!(tabs[1].0, agy);
        assert_eq!(reconcile_harness_filter(Some(&cc), &tabs), Some(cc));
        assert_eq!(reconcile_harness_filter(Some(&pi), &tabs), None);
        Ok(())
    }

    #[test]
    fn surfaces_scan_error_over_empty_state_and_formats_honest_turn_and_banner_labels()
    -> Result<(), beamshift_contracts::InvalidHarnessId> {
        assert_eq!(
            resolve_list_pane_empty_state(false, Some("Permission denied")),
            ListPaneEmptyState::ScanError(String::from("Permission denied"))
        );
        assert_eq!(
            resolve_list_pane_empty_state(true, Some("Permission denied")),
            ListPaneEmptyState::ScanError(String::from("Permission denied"))
        );
        assert_eq!(
            resolve_list_pane_empty_state(true, None),
            ListPaneEmptyState::Loading
        );
        assert_eq!(
            resolve_list_pane_empty_state(false, None),
            ListPaneEmptyState::Empty
        );

        assert_eq!(format_turn_count_header(1, false), "1 recent turn");
        assert_eq!(format_turn_count_header(12, false), "12 recent turns");
        assert_eq!(format_turn_count_header(40, true), "40+ recent turns");

        let truncated_origin = ImportedSessionOriginDto {
            harness: HarnessId::parse("cc")?,
            harness_label: String::from("Claude Code"),
            source_session_id: String::from("cc-81f02a4b"),
            mode: TerminalSessionImportModeWire::Resume,
            history_truncated: true,
            imported_turn_count: 40,
        };
        assert_eq!(
            format_imported_origin_banner(&truncated_origin),
            "Imported from Claude Code · cc-81f02a4b · Showing recent 40 turns · full context resumes in harness"
        );

        let full_origin = ImportedSessionOriginDto {
            history_truncated: false,
            imported_turn_count: 6,
            ..truncated_origin
        };
        assert_eq!(
            format_imported_origin_banner(&full_origin),
            "Imported from Claude Code · cc-81f02a4b"
        );
        assert_eq!(
            finite_f64_to_i64(1_797_843_600_000.0),
            Some(1_797_843_600_000)
        );
        assert_eq!(finite_f64_to_i64(-42.0), Some(-42));
        assert_eq!(finite_f64_to_i64(f64::NAN), None);
        Ok(())
    }

    #[test]
    fn computes_already_imported_cta_and_resume_vs_fork_hints()
    -> Result<(), beamshift_contracts::InvalidHarnessId> {
        let fresh = make_session("cc", "CC", "cc-1", Some("Fresh"), None, Some(1_000), None)?;
        let imported = make_session(
            "cc",
            "CC",
            "cc-2",
            Some("Imported"),
            None,
            Some(1_000),
            Some(34),
        )?;

        assert_eq!(
            primary_import_cta(&fresh, TerminalSessionImportModeWire::Resume, false),
            PrimaryImportCta::ImportAndResume
        );
        assert_eq!(
            primary_import_cta(&fresh, TerminalSessionImportModeWire::Fork, false),
            PrimaryImportCta::ForkAndResume
        );
        assert_eq!(
            primary_import_cta(&imported, TerminalSessionImportModeWire::Resume, false),
            PrimaryImportCta::OpenExisting {
                conversation_id: 34
            }
        );
        assert_eq!(
            primary_import_cta(&imported, TerminalSessionImportModeWire::Resume, false).label(),
            "Open chat #34"
        );
        assert_eq!(
            primary_import_cta(&fresh, TerminalSessionImportModeWire::Resume, true),
            PrimaryImportCta::Importing
        );

        assert_eq!(
            import_mode_hint(TerminalSessionImportModeWire::Resume),
            "Continues this session ID (exit any terminal using it first)"
        );
        assert_eq!(
            import_mode_hint(TerminalSessionImportModeWire::Fork),
            "Branches a new session ID; original stays untouched"
        );
        assert_eq!(
            format_relative_age(Some(1_000), 1_000 + 120_000).as_deref(),
            Some("2m")
        );
        assert_eq!(format_relative_age(None, 1_000), None);
        Ok(())
    }
}
