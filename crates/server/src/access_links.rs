// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_core::access::{
    AccessLinkRecord, AccessStore, CreateAccessLinkSpec, RoleId, RoleRecord,
};
use beamshift_core::auth::{DEFAULT_TOKEN_TTL_SECS, SecretToken};
use beamshift_store::{SqliteStore, StoreError};

use crate::server_urls::format_redeem_url;

pub const DEFAULT_TTL_MINS: i64 = 10;
pub const MIN_TTL_MINS: i64 = 1;
pub const MAX_TTL_MINS: i64 = 1_440;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkLifetime {
    OneTimeMinutes(i64),
    Permanent,
}

#[derive(Debug)]
pub enum MintAccessLinkError {
    ConflictingLifetime,
    InvalidTtlMinutes(i64),
    RoleNotFound(String),
    Store(StoreError),
}

impl fmt::Display for MintAccessLinkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConflictingLifetime => {
                formatter.write_str("permanent access links cannot also specify ttl_mins")
            }
            Self::InvalidTtlMinutes(value) => write!(
                formatter,
                "--ttl-mins must be between {MIN_TTL_MINS} and {MAX_TTL_MINS}, got {value}"
            ),
            Self::RoleNotFound(selector) => write!(formatter, "role '{selector}' was not found"),
            Self::Store(err) => write!(formatter, "{err}"),
        }
    }
}

impl Error for MintAccessLinkError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(source) => Some(source),
            Self::ConflictingLifetime | Self::InvalidTtlMinutes(_) | Self::RoleNotFound(_) => None,
        }
    }
}

pub fn resolve_lifetime(
    permanent: bool,
    ttl_mins: Option<i64>,
) -> Result<LinkLifetime, MintAccessLinkError> {
    if permanent {
        if ttl_mins.is_some() {
            return Err(MintAccessLinkError::ConflictingLifetime);
        }
        return Ok(LinkLifetime::Permanent);
    }
    let minutes = ttl_mins.unwrap_or(DEFAULT_TTL_MINS);
    if !(MIN_TTL_MINS..=MAX_TTL_MINS).contains(&minutes) {
        return Err(MintAccessLinkError::InvalidTtlMinutes(minutes));
    }
    Ok(LinkLifetime::OneTimeMinutes(minutes))
}

pub fn resolve_role(
    store: &SqliteStore,
    selector: &str,
) -> Result<RoleRecord, MintAccessLinkError> {
    let trimmed = selector.trim();
    if let Some(role) = store
        .get_role_by_name(trimmed)
        .map_err(MintAccessLinkError::Store)?
    {
        return Ok(role);
    }
    if let Ok(raw_id) = trimmed.parse::<i64>()
        && let Ok(role_id) = RoleId::new(raw_id)
        && let Some(role) = store
            .get_role(role_id)
            .map_err(MintAccessLinkError::Store)?
    {
        return Ok(role);
    }
    Err(MintAccessLinkError::RoleNotFound(trimmed.to_owned()))
}

pub fn mint_access_link(
    store: &SqliteStore,
    role_selector: &str,
    label: Option<String>,
    lifetime: LinkLifetime,
) -> Result<(AccessLinkRecord, SecretToken), MintAccessLinkError> {
    let role = resolve_role(store, role_selector)?;
    let (single_use, ttl_secs) = match lifetime {
        LinkLifetime::Permanent => (false, None),
        LinkLifetime::OneTimeMinutes(minutes) => {
            let secs = u64::try_from(minutes)
                .ok()
                .and_then(|value| value.checked_mul(60))
                .unwrap_or_else(|| DEFAULT_TOKEN_TTL_SECS.max(1).cast_unsigned());
            (true, Some(secs))
        }
    };
    let spec = CreateAccessLinkSpec {
        role_id: role.id,
        label,
        single_use,
        ttl_secs,
        created_by_link_id: None,
    };
    store
        .create_access_link(&spec)
        .map_err(MintAccessLinkError::Store)
}

#[must_use]
pub fn format_authorize_output(
    base_urls: &[String],
    link: &AccessLinkRecord,
    secret: &SecretToken,
    lifetime: LinkLifetime,
) -> (String, Vec<String>) {
    let mut details = vec![format!("role: {}", link.role_name)];
    if let Some(label) = link.label.as_deref() {
        details.push(format!("label: {label}"));
    }
    if let LinkLifetime::OneTimeMinutes(minutes) = lifetime {
        let unit = if minutes == 1 { "minute" } else { "minutes" };
        details.push(format!("expires in {minutes} {unit}"));
    }
    let lead = match (lifetime, base_urls.len() > 1) {
        (LinkLifetime::Permanent, false) => "Open this reusable permanent link in your browser",
        (LinkLifetime::Permanent, true) => {
            "Open one of these reusable permanent links in your browser"
        }
        (LinkLifetime::OneTimeMinutes(_), false) => "Open this one-time link in your browser",
        (LinkLifetime::OneTimeMinutes(_), true) => {
            "Open one of these one-time links in your browser"
        }
    };
    let header = format!("{lead} ({}):", details.join(", "));
    let token = secret.expose_secret();
    let redeem_urls = base_urls
        .iter()
        .map(|base_url| format_redeem_url(base_url, token))
        .collect();
    (header, redeem_urls)
}
