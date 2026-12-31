// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use beamshift_contracts::{AccessLinkDto, AccessLinkStatusWire, RoleSummaryDto};

use crate::access::{ResolvedPermissionScopes, SchemaIndex};
use crate::sessions::format_relative_age;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AccessLinkStatusFilter {
    #[default]
    All,
    Active,
    Used,
    Expired,
    Revoked,
}

impl AccessLinkStatusFilter {
    pub const ALL: [Self; 5] = [
        Self::All,
        Self::Active,
        Self::Used,
        Self::Expired,
        Self::Revoked,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Active => "Active",
            Self::Used => "Used",
            Self::Expired => "Expired",
            Self::Revoked => "Revoked",
        }
    }

    #[must_use]
    pub const fn admits(self, status: AccessLinkStatusWire) -> bool {
        match self {
            Self::All => true,
            Self::Active => matches!(status, AccessLinkStatusWire::Active),
            Self::Used => matches!(status, AccessLinkStatusWire::Used),
            Self::Expired => matches!(status, AccessLinkStatusWire::Expired),
            Self::Revoked => matches!(status, AccessLinkStatusWire::Revoked),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PermTreeFilter {
    #[default]
    All,
    Granted,
    Implied,
}

impl PermTreeFilter {
    pub const ALL: [Self; 3] = [Self::All, Self::Granted, Self::Implied];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Granted => "Granted",
            Self::Implied => "Implied",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TtlPreset {
    #[default]
    Minutes10,
    Hour1,
    Hours24,
}

impl TtlPreset {
    pub const ALL: [Self; 3] = [Self::Minutes10, Self::Hour1, Self::Hours24];

    #[must_use]
    pub const fn mins(self) -> u32 {
        match self {
            Self::Minutes10 => 10,
            Self::Hour1 => 60,
            Self::Hours24 => 24 * 60,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Minutes10 => "10 minutes",
            Self::Hour1 => "1 hour",
            Self::Hours24 => "24 hours",
        }
    }

    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Minutes10 => "10m",
            Self::Hour1 => "1h",
            Self::Hours24 => "24h",
        }
    }
}

#[must_use]
pub fn build_redeem_url(origin: Option<&str>, redeem_path: &str) -> (String, bool) {
    let clean_origin = origin
        .map(|value| value.trim().trim_end_matches('/'))
        .filter(|value| !value.is_empty());
    let Some(base) = clean_origin else {
        return (redeem_path.to_owned(), false);
    };
    let full = if redeem_path.starts_with('/') {
        format!("{base}{redeem_path}")
    } else {
        format!("{base}/{redeem_path}")
    };
    (full, true)
}

#[must_use]
pub fn window_origin() -> Option<String> {
    let win = web_sys::window()?;
    match win.location().origin() {
        Ok(origin) if !origin.is_empty() && origin != "null" => Some(origin),
        Ok(_) => None,
        Err(err) => {
            web_sys::console::warn_2(&"window.location.origin failed".into(), &err);
            None
        }
    }
}

#[must_use]
pub fn filter_access_links<'a>(
    links: &'a [AccessLinkDto],
    status_filter: AccessLinkStatusFilter,
    query: &str,
) -> Vec<&'a AccessLinkDto> {
    let needle = query.trim().to_lowercase();
    links
        .iter()
        .filter(|link| status_filter.admits(link.status))
        .filter(|link| {
            if needle.is_empty() {
                return true;
            }
            link.label
                .as_deref()
                .is_some_and(|label| label.to_lowercase().contains(&needle))
                || link.role_name.to_lowercase().contains(&needle)
        })
        .collect()
}

#[must_use]
pub fn link_display_label(link: &AccessLinkDto) -> String {
    link.label
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map_or_else(|| format!("Link #{}", link.id), str::to_owned)
}

#[must_use]
pub const fn link_status_label(status: AccessLinkStatusWire) -> &'static str {
    match status {
        AccessLinkStatusWire::Active => "Active",
        AccessLinkStatusWire::Used => "Used",
        AccessLinkStatusWire::Expired => "Expired",
        AccessLinkStatusWire::Revoked => "Revoked",
        AccessLinkStatusWire::Unknown => "Unknown",
    }
}

#[must_use]
pub const fn link_status_class(status: AccessLinkStatusWire) -> &'static str {
    match status {
        AccessLinkStatusWire::Active => "is-live",
        AccessLinkStatusWire::Used => "is-info",
        AccessLinkStatusWire::Expired => "is-warn",
        AccessLinkStatusWire::Revoked => "is-danger",
        AccessLinkStatusWire::Unknown => "",
    }
}

#[must_use]
pub const fn link_status_dot_class(status: AccessLinkStatusWire) -> &'static str {
    match status {
        AccessLinkStatusWire::Active => "bg-live",
        AccessLinkStatusWire::Used => "bg-info",
        AccessLinkStatusWire::Expired => "bg-warn",
        AccessLinkStatusWire::Revoked => "bg-danger-text",
        AccessLinkStatusWire::Unknown => "bg-text-faint",
    }
}

#[must_use]
pub fn format_session_count(count: u64, long: bool) -> String {
    match (count, long) {
        (1, true) => String::from("1 active session"),
        (_, true) => format!("{count} active sessions"),
        (1, false) => String::from("1 session"),
        (_, false) => format!("{count} sessions"),
    }
}

#[must_use]
pub fn format_timestamp_relative(timestamp_ms: i64, now_secs: u64) -> String {
    let ts_secs = u64::try_from(timestamp_ms).map_or(0, |ms| Duration::from_millis(ms).as_secs());
    if ts_secs > now_secs {
        let remaining = ts_secs.saturating_sub(now_secs);
        if remaining < 60 {
            return String::from("in <1m");
        }
        let mins = remaining / 60;
        if mins < 60 {
            return format!("in {mins}m");
        }
        let hours = mins / 60;
        if hours < 24 {
            return format!("in {hours}h");
        }
        let days = hours / 24;
        return format!("in {days}d");
    }
    format_relative_age(timestamp_ms, now_secs)
}

#[must_use]
pub fn link_expiry_summary(link: &AccessLinkDto, now_secs: u64) -> String {
    if let Some(revoked_at) = link.revoked_at {
        return format!(
            "Revoked {}",
            format_timestamp_relative(revoked_at, now_secs)
        );
    }
    if link.single_use
        && let Some(used_at) = link.used_at
    {
        return format!("Redeemed {}", format_timestamp_relative(used_at, now_secs));
    }
    if let Some(expires_at) = link.expires_at {
        let relative = format_timestamp_relative(expires_at, now_secs);
        if link.status == AccessLinkStatusWire::Expired {
            return format!("Expired {relative}");
        }
        return format!("Expires {relative}");
    }
    String::from("Until revoked")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleDeleteBlockReason {
    Immutable,
    ActiveLinks(u64),
    ActiveSessions(u64),
    ActiveLinksAndSessions { links: u64, sessions: u64 },
}

impl RoleDeleteBlockReason {
    #[must_use]
    pub fn tooltip(self) -> String {
        match self {
            Self::Immutable => String::from("Seeded roles cannot be deleted."),
            Self::ActiveLinks(1) => String::from("Revoke 1 active link before deleting this role."),
            Self::ActiveLinks(count) => {
                format!("Revoke {count} active links before deleting this role.")
            }
            Self::ActiveSessions(1) => {
                String::from("End 1 active session before deleting this role.")
            }
            Self::ActiveSessions(count) => {
                format!("End {count} active sessions before deleting this role.")
            }
            Self::ActiveLinksAndSessions { links, sessions } => {
                let link_word = if links == 1 { "link" } else { "links" };
                let session_word = if sessions == 1 { "session" } else { "sessions" };
                format!(
                    "Revoke {links} active {link_word} and end {sessions} active {session_word} before deleting this role."
                )
            }
        }
    }
}

#[must_use]
pub fn role_active_session_count(role_id: i64, links: &[AccessLinkDto]) -> u64 {
    links
        .iter()
        .filter(|link| link.role_id == role_id)
        .map(|link| link.active_session_count)
        .fold(0_u64, u64::saturating_add)
}

#[must_use]
pub fn role_delete_block_reason(
    role: &RoleSummaryDto,
    links: &[AccessLinkDto],
) -> Option<RoleDeleteBlockReason> {
    if role.immutable {
        return Some(RoleDeleteBlockReason::Immutable);
    }
    let active_links = role.active_link_count;
    let active_sessions = role_active_session_count(role.id, links);
    match (active_links, active_sessions) {
        (0, 0) => None,
        (links_count, 0) => Some(RoleDeleteBlockReason::ActiveLinks(links_count)),
        (0, sessions_count) => Some(RoleDeleteBlockReason::ActiveSessions(sessions_count)),
        (links_count, sessions_count) => Some(RoleDeleteBlockReason::ActiveLinksAndSessions {
            links: links_count,
            sessions: sessions_count,
        }),
    }
}

#[must_use]
pub fn count_role_effective(dag: &HashMap<i64, ResolvedPermissionScopes>) -> (usize, usize, usize) {
    let mut direct = 0_usize;
    let mut implied_only = 0_usize;
    for entry in dag.values() {
        if entry.any_direct() {
            direct += 1;
        } else if entry.any_implied() {
            implied_only += 1;
        }
    }
    (direct, implied_only, direct + implied_only)
}

#[must_use]
pub fn namespace_display_label(path: &[String]) -> String {
    let refs: Vec<&str> = path.iter().map(String::as_str).collect();
    match refs.as_slice() {
        ["projects"] => String::from("Projects"),
        ["project"] => String::from("Project"),
        ["project", "board"] => String::from("Board"),
        ["project", "files"] => String::from("Files"),
        ["project", "vm"] => String::from("VM"),
        ["project" | "host", "shell"] => String::from("Shell"),
        ["project", "manager"] => String::from("Manager"),
        ["project", "worktrees"] => String::from("Worktrees"),
        ["host"] => String::from("Host"),
        ["host", "commands"] => String::from("Commands"),
        ["host", "fs"] => String::from("Filesystem"),
        ["host", "dashboard"] => String::from("Dashboard"),
        ["host", "scratch"] => String::from("Scratch"),
        ["host", "harnesses"] => String::from("Harnesses"),
        ["host", "network"] => String::from("Network"),
        ["host", "vms"] => String::from("VMs"),
        ["access"] => String::from("Access"),
        ["access", "roles"] => String::from("Roles"),
        ["access", "links"] => String::from("Links"),
        _ => path
            .last()
            .map_or_else(String::new, |segment| title_case_segment(segment)),
    }
}

fn project_permission_labels(refs: &[&str], name: &str) -> Option<(&'static str, &'static str)> {
    Some(match (refs, name) {
        (["projects"], "read") => ("Read all projects", "All projects read"),
        (["projects"], "create") => ("Create project", "Projects create"),
        (["project"], "read") => ("Open project", "Project open"),
        (["project"], "update") => ("Edit settings", "Project edit"),
        (["project"], "delete") => ("Delete project", "Project delete"),
        (["project", "board"], "read") => ("Read tasks and comments", "Board read"),
        (["project", "board"], "write") => ("Create and edit tasks, post comments", "Board write"),
        (["project", "board"], "decide") => ("Approve drafts and requests", "Board decide"),
        (["project", "files"], "read") => ("Browse and download files", "Files read"),
        (["project", "files"], "share") => ("Upload and share attachments", "Files share"),
        (["project", "vm"], "read") => ("Inspect VM status", "VM read"),
        (["project", "vm"], "use") => ("Launch and attach terminals", "VM use"),
        (["project", "vm"], "stop") => ("Stop running VM", "VM stop"),
        (["project", "shell"], "local") => ("Open local host shell", "Local shell"),
        (["project", "manager"], "read") => ("Read manager sessions", "Manager read"),
        (["project", "manager"], "write") => {
            ("Send prompts and steer manager sessions", "Manager write")
        }
        (["project", "worktrees"], "read") => ("List git worktrees", "Worktrees read"),
        (["project", "worktrees"], "write") => ("Create and remove worktrees", "Worktrees write"),
        _ => return None,
    })
}

fn host_and_access_permission_labels(
    refs: &[&str],
    name: &str,
) -> Option<(&'static str, &'static str)> {
    Some(match (refs, name) {
        (["host", "commands"], "read") => ("View pending host requests", "Commands read"),
        (["host", "commands"], "decide") => ("Approve and deny host commands", "Commands decide"),
        (["host", "fs"], "browse") => ("Browse host directories", "Host browse"),
        (["host", "fs"], "mkdir") => ("Create host directories", "Host mkdir"),
        (["host", "dashboard"], "read") => ("View overview and host vitals", "Dashboard read"),
        (["host", "scratch"], "use") => ("Start scratch workspaces", "Scratch use"),
        (["host", "shell"], "use") => ("Open host terminal in home folder", "Host shell use"),
        (["host", "harnesses"], "manage") => {
            ("Configure harnesses and consent", "Harnesses manage")
        }
        (["host", "network"], "read") => ("View host TLS and network diagnostics", "Network read"),
        (["host", "vms"], "stop") => ("Stop unassigned VMs", "Host VMs stop"),
        (["access", "roles"], "read") => ("View roles and permissions", "Roles read"),
        (["access", "roles"], "write") => ("Create, edit, and delete roles", "Roles write"),
        (["access", "links"], "read") => ("View links and session counts", "Links read"),
        (["access", "links"], "write") => ("Create, relabel, and revoke links", "Links write"),
        _ => return None,
    })
}

#[must_use]
pub fn permission_display_labels(path: &[String], name: &str) -> (String, String) {
    let refs: Vec<&str> = path.iter().map(String::as_str).collect();
    if let Some((long, short)) = project_permission_labels(&refs, name)
        .or_else(|| host_and_access_permission_labels(&refs, name))
    {
        return (String::from(long), String::from(short));
    }
    let group = namespace_display_label(path);
    let label = title_case_segment(name);
    (label.clone(), format!("{group} {label}"))
}

#[must_use]
pub fn format_implied_by(schema: &SchemaIndex, source_ids: &BTreeSet<i64>) -> String {
    let mut labels = Vec::new();
    for &source_id in source_ids {
        let short = schema.permission_path(source_id).map_or_else(
            || format!("#{source_id}"),
            |(ns_path, name)| permission_display_labels(&ns_path, &name).1,
        );
        if !labels.contains(&short) {
            labels.push(short);
        }
    }
    match labels.as_slice() {
        [] => String::new(),
        [only] => format!("Implied by {only}"),
        [first, rest @ ..] => format!("Implied by {first} +{}", rest.len()),
    }
}

fn title_case_segment(segment: &str) -> String {
    let mut chars = segment.chars();
    match chars.next() {
        Some(first) => {
            let mut out = String::with_capacity(segment.len());
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
            out
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        AccessLinkDto, AccessLinkStatusWire, EffectivePermissionsDto, ExplicitGrantsDto,
        RoleSummaryDto,
    };

    use super::{
        AccessLinkStatusFilter, RoleDeleteBlockReason, TtlPreset, build_redeem_url,
        filter_access_links, format_timestamp_relative, link_display_label, link_status_class,
        role_delete_block_reason,
    };

    fn sample_role(id: i64, immutable: bool, active_link_count: u64) -> RoleSummaryDto {
        RoleSummaryDto {
            id,
            name: String::from("Custom Role"),
            immutable,
            explicit_grants: ExplicitGrantsDto::default(),
            effective: EffectivePermissionsDto::default(),
            active_link_count,
            created_at: 100,
            updated_at: 100,
        }
    }

    fn sample_link(
        id: i64,
        label: Option<&str>,
        role_name: &str,
        status: AccessLinkStatusWire,
    ) -> AccessLinkDto {
        AccessLinkDto {
            id,
            label: label.map(str::to_owned),
            role_id: 1,
            role_name: role_name.to_owned(),
            single_use: false,
            status,
            active_session_count: 1,
            expires_at: None,
            used_at: None,
            revoked_at: None,
            created_by_link_id: None,
            created_at: 100,
        }
    }

    #[test]
    fn build_redeem_url_joins_origin_and_path_cleanly() {
        assert_eq!(
            build_redeem_url(Some("https://beamshift.local"), "/auth/redeem?token=abc"),
            (
                String::from("https://beamshift.local/auth/redeem?token=abc"),
                true
            )
        );
        assert_eq!(
            build_redeem_url(Some("https://beamshift.local/"), "/auth/redeem?token=abc"),
            (
                String::from("https://beamshift.local/auth/redeem?token=abc"),
                true
            )
        );
        assert_eq!(
            build_redeem_url(Some("http://127.0.0.1:4173"), "auth/redeem?token=xyz"),
            (
                String::from("http://127.0.0.1:4173/auth/redeem?token=xyz"),
                true
            )
        );
        assert_eq!(
            build_redeem_url(None, "/auth/redeem?token=abc"),
            (String::from("/auth/redeem?token=abc"), false)
        );
        assert_eq!(
            build_redeem_url(Some(""), "/auth/redeem?token=abc"),
            (String::from("/auth/redeem?token=abc"), false)
        );
    }

    #[test]
    fn ttl_presets_status_classes_and_ms_timestamps_match_contract() {
        assert_eq!(
            TtlPreset::ALL
                .into_iter()
                .map(TtlPreset::short_label)
                .collect::<Vec<_>>(),
            vec!["10m", "1h", "24h"]
        );
        assert_eq!(link_status_class(AccessLinkStatusWire::Active), "is-live");
        assert_eq!(link_status_class(AccessLinkStatusWire::Used), "is-info");
        assert_eq!(link_status_class(AccessLinkStatusWire::Expired), "is-warn");
        assert_eq!(
            link_status_class(AccessLinkStatusWire::Revoked),
            "is-danger"
        );
        assert_eq!(
            format_timestamp_relative(1_700_000_600_000, 1_700_000_000),
            "in 10m"
        );
        assert_eq!(
            format_timestamp_relative(1_699_999_400_000, 1_700_000_000),
            "10m ago"
        );
    }

    #[test]
    fn filter_access_links_filters_by_status_and_query() {
        let links = vec![
            sample_link(
                1,
                Some("Alex: Review Machine"),
                "Project Reviewer",
                AccessLinkStatusWire::Active,
            ),
            sample_link(
                2,
                Some("CI Runner"),
                "Security Audit",
                AccessLinkStatusWire::Used,
            ),
            sample_link(
                3,
                None,
                "Frontend Contributor",
                AccessLinkStatusWire::Expired,
            ),
            sample_link(
                4,
                Some("Old staging"),
                "Project Reviewer",
                AccessLinkStatusWire::Revoked,
            ),
        ];

        assert_eq!(
            filter_access_links(&links, AccessLinkStatusFilter::All, "").len(),
            4
        );
        assert_eq!(
            filter_access_links(&links, AccessLinkStatusFilter::Active, "")
                .into_iter()
                .map(|l| l.id)
                .collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(
            filter_access_links(&links, AccessLinkStatusFilter::Used, "")
                .into_iter()
                .map(|l| l.id)
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(
            filter_access_links(&links, AccessLinkStatusFilter::Expired, "")
                .into_iter()
                .map(|l| l.id)
                .collect::<Vec<_>>(),
            vec![3]
        );
        assert_eq!(
            filter_access_links(&links, AccessLinkStatusFilter::Revoked, "")
                .into_iter()
                .map(|l| l.id)
                .collect::<Vec<_>>(),
            vec![4]
        );
        assert_eq!(
            filter_access_links(&links, AccessLinkStatusFilter::All, "reviewer")
                .into_iter()
                .map(|l| l.id)
                .collect::<Vec<_>>(),
            vec![1, 4]
        );
        assert_eq!(
            filter_access_links(&links, AccessLinkStatusFilter::Active, "alex")
                .into_iter()
                .map(|l| l.id)
                .collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(link_display_label(&links[2]), "Link #3");
    }

    #[test]
    fn role_delete_allows_custom_role_with_only_inactive_historical_links() {
        let role = sample_role(5, false, 0);
        let historical_links = vec![
            AccessLinkDto {
                role_id: 5,
                active_session_count: 0,
                ..sample_link(
                    10,
                    Some("Revoked"),
                    "Custom Role",
                    AccessLinkStatusWire::Revoked,
                )
            },
            AccessLinkDto {
                role_id: 5,
                active_session_count: 0,
                ..sample_link(
                    11,
                    Some("Expired"),
                    "Custom Role",
                    AccessLinkStatusWire::Expired,
                )
            },
            AccessLinkDto {
                role_id: 5,
                active_session_count: 0,
                ..sample_link(12, Some("Used"), "Custom Role", AccessLinkStatusWire::Used)
            },
        ];

        assert_eq!(role_delete_block_reason(&role, &historical_links), None);
    }

    #[test]
    fn role_delete_blocks_only_on_immutable_active_links_or_active_sessions() {
        let immutable = sample_role(1, true, 0);
        assert_eq!(
            role_delete_block_reason(&immutable, &[]),
            Some(RoleDeleteBlockReason::Immutable)
        );

        let with_active_link = sample_role(2, false, 2);
        assert_eq!(
            role_delete_block_reason(&with_active_link, &[]),
            Some(RoleDeleteBlockReason::ActiveLinks(2))
        );

        let with_active_session_on_used_link = sample_role(3, false, 0);
        let used_link_with_session = vec![AccessLinkDto {
            role_id: 3,
            active_session_count: 1,
            ..sample_link(20, Some("Used"), "Custom Role", AccessLinkStatusWire::Used)
        }];
        assert_eq!(
            role_delete_block_reason(&with_active_session_on_used_link, &used_link_with_session),
            Some(RoleDeleteBlockReason::ActiveSessions(1))
        );

        let with_both = sample_role(3, false, 1);
        assert_eq!(
            role_delete_block_reason(&with_both, &used_link_with_session),
            Some(RoleDeleteBlockReason::ActiveLinksAndSessions {
                links: 1,
                sessions: 1,
            })
        );
    }
}
