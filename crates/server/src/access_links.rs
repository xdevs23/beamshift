// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_core::access::{
    AccessLinkRecord, AccessStore, CreateAccessLinkSpec, RoleId, RoleRecord,
};
use beamshift_core::auth::{DEFAULT_TOKEN_TTL_SECS, SecretToken};
use beamshift_store::{SqliteStore, StoreError};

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

#[cfg(test)]
mod tests {
    use std::env;
    use std::error::Error;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::access::SEEDED_OWNER_ROLE_NAME;
    use uuid::Uuid;

    use super::*;

    struct TestStore {
        dir: PathBuf,
        store: SqliteStore,
    }

    impl TestStore {
        fn new() -> Result<Self, Box<dyn Error>> {
            let dir = env::temp_dir().join(format!("beamshift-access-links-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir)?;
            let store = SqliteStore::open(&dir)?;
            Ok(Self { dir, store })
        }
    }

    impl Drop for TestStore {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.dir)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.dir.display());
            }
        }
    }

    #[test]
    fn resolve_lifetime_validates_defaults_bounds_and_conflicts() -> Result<(), Box<dyn Error>> {
        assert_eq!(
            resolve_lifetime(false, None)?,
            LinkLifetime::OneTimeMinutes(10)
        );
        assert_eq!(resolve_lifetime(true, None)?, LinkLifetime::Permanent);
        assert!(matches!(
            resolve_lifetime(false, Some(0)),
            Err(MintAccessLinkError::InvalidTtlMinutes(0))
        ));
        assert!(matches!(
            resolve_lifetime(false, Some(1_441)),
            Err(MintAccessLinkError::InvalidTtlMinutes(1_441))
        ));
        assert!(matches!(
            resolve_lifetime(true, Some(15)),
            Err(MintAccessLinkError::ConflictingLifetime)
        ));
        Ok(())
    }

    #[test]
    fn resolve_role_prefers_exact_numeric_name_over_role_id() -> Result<(), Box<dyn Error>> {
        let fixture = TestStore::new()?;
        let store = &fixture.store;
        let owner = store
            .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
            .ok_or("missing seeded owner")?;
        let numeric_name = owner.id.as_i64().to_string();
        let named_numeric = store.create_role(&numeric_name)?;
        let resolved = resolve_role(store, &numeric_name)?;
        assert_eq!(resolved.id, named_numeric.id);
        assert_eq!(resolved.name, numeric_name);
        Ok(())
    }

    #[test]
    fn mint_resolves_owner_custom_name_and_numeric_id() -> Result<(), Box<dyn Error>> {
        let fixture = TestStore::new()?;
        let store = &fixture.store;
        let custom = store.create_role("reviewer")?;

        let (owner_link, owner_secret) = mint_access_link(
            store,
            "owner",
            Some("Laptop".to_owned()),
            LinkLifetime::OneTimeMinutes(15),
        )?;
        assert_eq!(owner_link.role_name, "owner");
        assert_eq!(owner_link.label.as_deref(), Some("Laptop"));
        assert!(owner_link.single_use);
        assert!(owner_link.expires_at.is_some());
        assert!(!owner_secret.expose_secret().is_empty());

        let (by_name, _) = mint_access_link(store, "reviewer", None, LinkLifetime::Permanent)?;
        assert_eq!(by_name.role_id, custom.id);
        assert_eq!(by_name.role_name, "reviewer");
        assert!(!by_name.single_use);
        assert_eq!(by_name.expires_at, None);

        let id_arg = custom.id.as_i64().to_string();
        let (by_id, _) = mint_access_link(
            store,
            &id_arg,
            Some("Phone".to_owned()),
            LinkLifetime::Permanent,
        )?;
        assert_eq!(by_id.role_id, custom.id);
        assert_eq!(by_id.label.as_deref(), Some("Phone"));
        assert!(!by_id.single_use);
        Ok(())
    }

    #[test]
    fn mint_fails_for_unknown_role() -> Result<(), Box<dyn Error>> {
        let fixture = TestStore::new()?;
        let outcome = mint_access_link(
            &fixture.store,
            "does-not-exist",
            None,
            LinkLifetime::OneTimeMinutes(10),
        );
        assert!(matches!(outcome, Err(MintAccessLinkError::RoleNotFound(_))));
        Ok(())
    }
}
