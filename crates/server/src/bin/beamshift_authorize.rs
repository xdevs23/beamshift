// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use beamshift_core::access::{
    AccessLinkRecord, AccessStore, CreateAccessLinkSpec, RoleId, RoleRecord, SEEDED_OWNER_ROLE_NAME,
};
use beamshift_core::auth::{DEFAULT_TOKEN_TTL_SECS, SecretToken};
use beamshift_store::{SqliteStore, StoreError};
use clap::Parser;

const URL_ENV_VAR: &str = "BEAMSHIFT_URL";
const DEFAULT_TTL_MINS: i64 = 10;
const MIN_TTL_MINS: i64 = 1;
const MAX_TTL_MINS: i64 = 1_440;

#[derive(Debug, Parser)]
#[command(name = "beamshift-authorize", version)]
struct Args {
    #[arg(long)]
    data_dir: Option<PathBuf>,
    #[arg(long)]
    url: Option<String>,
    #[arg(long, default_value = SEEDED_OWNER_ROLE_NAME)]
    role: String,
    #[arg(long)]
    label: Option<String>,
    #[arg(
        long,
        conflicts_with = "permanent",
        value_parser = clap::value_parser!(i64).range(MIN_TTL_MINS..=MAX_TTL_MINS)
    )]
    ttl_mins: Option<i64>,
    #[arg(long, conflicts_with = "ttl_mins")]
    permanent: bool,
    #[arg(long, conflicts_with = "url")]
    tls: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkLifetime {
    OneTimeMinutes(i64),
    Permanent,
}

#[derive(Debug)]
enum AuthorizeError {
    InvalidTtlMinutes(i64),
    RoleNotFound(String),
    Store(StoreError),
}

impl std::fmt::Display for AuthorizeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidTtlMinutes(value) => write!(
                formatter,
                "--ttl-mins must be between {MIN_TTL_MINS} and {MAX_TTL_MINS}, got {value}"
            ),
            Self::RoleNotFound(selector) => write!(formatter, "role '{selector}' was not found"),
            Self::Store(err) => write!(formatter, "{err}"),
        }
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    let data_dir = args.data_dir.unwrap_or_else(default_data_dir);
    let base_url = match (args.url, env_non_empty(URL_ENV_VAR), args.tls) {
        (Some(url), _, _) | (None, Some(url), false) => url,
        (None, Some(_), true) => {
            eprintln!(
                "beamshift-authorize: --tls cannot be combined with {URL_ENV_VAR}. \
                 Put the https:// address in {URL_ENV_VAR} or unset it."
            );
            return ExitCode::FAILURE;
        }
        (None, None, tls) => {
            let scheme = if tls { "https" } else { "http" };
            format!("{scheme}://127.0.0.1:8787")
        }
    };
    let base_url = base_url.trim_end_matches('/');

    let store = match SqliteStore::open(&data_dir) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("beamshift-authorize: failed to open store: {err}");
            return ExitCode::FAILURE;
        }
    };

    let lifetime = match resolve_lifetime(args.permanent, args.ttl_mins) {
        Ok(lifetime) => lifetime,
        Err(err) => {
            eprintln!("beamshift-authorize: {err}");
            return ExitCode::FAILURE;
        }
    };
    let (link, secret) = match mint_access_link(&store, &args.role, args.label, lifetime) {
        Ok(created) => created,
        Err(err) => {
            eprintln!("beamshift-authorize: failed to create access link: {err}");
            return ExitCode::FAILURE;
        }
    };

    let (header, redeem_url) = format_output(base_url, &link, &secret, lifetime);
    println!("{header}");
    println!("{redeem_url}");
    ExitCode::SUCCESS
}

fn resolve_lifetime(
    permanent: bool,
    ttl_mins: Option<i64>,
) -> Result<LinkLifetime, AuthorizeError> {
    if permanent {
        return Ok(LinkLifetime::Permanent);
    }
    let minutes = ttl_mins.unwrap_or(DEFAULT_TTL_MINS);
    if !(MIN_TTL_MINS..=MAX_TTL_MINS).contains(&minutes) {
        return Err(AuthorizeError::InvalidTtlMinutes(minutes));
    }
    Ok(LinkLifetime::OneTimeMinutes(minutes))
}

fn resolve_role(store: &SqliteStore, selector: &str) -> Result<RoleRecord, AuthorizeError> {
    let trimmed = selector.trim();
    if let Some(role) = store
        .get_role_by_name(trimmed)
        .map_err(AuthorizeError::Store)?
    {
        return Ok(role);
    }
    if let Ok(raw_id) = trimmed.parse::<i64>()
        && let Ok(role_id) = RoleId::new(raw_id)
        && let Some(role) = store.get_role(role_id).map_err(AuthorizeError::Store)?
    {
        return Ok(role);
    }
    Err(AuthorizeError::RoleNotFound(trimmed.to_owned()))
}

fn mint_access_link(
    store: &SqliteStore,
    role_selector: &str,
    label: Option<String>,
    lifetime: LinkLifetime,
) -> Result<(AccessLinkRecord, SecretToken), AuthorizeError> {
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
        .map_err(AuthorizeError::Store)
}

fn format_output(
    base_url: &str,
    link: &AccessLinkRecord,
    secret: &SecretToken,
    lifetime: LinkLifetime,
) -> (String, String) {
    let label_suffix = link
        .label
        .as_deref()
        .map(|label| format!(", label: {label}"))
        .unwrap_or_default();
    let header = match lifetime {
        LinkLifetime::Permanent => format!(
            "Open this reusable permanent link in your browser (role: {}{label_suffix}):",
            link.role_name
        ),
        LinkLifetime::OneTimeMinutes(minutes) => format!(
            "Open this one-time link in your browser (role: {}{label_suffix}, expires in {minutes} {}):",
            link.role_name,
            if minutes == 1 { "minute" } else { "minutes" }
        ),
    };
    let redeem_url = format!("{base_url}/auth/redeem?token={}", secret.expose_secret());
    (header, redeem_url)
}

fn default_data_dir() -> PathBuf {
    env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".local/share"))
        })
        .unwrap_or_else(|| PathBuf::from(".local/share"))
        .join("beamshift")
}

fn env_non_empty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;

    use uuid::Uuid;

    use super::*;

    impl Error for AuthorizeError {}

    struct TestStore {
        dir: PathBuf,
        store: SqliteStore,
    }

    impl TestStore {
        fn new() -> Result<Self, Box<dyn Error>> {
            let dir = env::temp_dir().join(format!("beamshift-authorize-test-{}", Uuid::new_v4()));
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
    fn cli_defaults_to_owner_role_and_ten_minute_ttl() -> Result<(), Box<dyn Error>> {
        let args = Args::try_parse_from(["beamshift-authorize"])?;
        assert_eq!(args.role, SEEDED_OWNER_ROLE_NAME);
        assert_eq!(args.label, None);
        assert!(!args.permanent);
        assert_eq!(args.ttl_mins, None);
        assert_eq!(
            resolve_lifetime(args.permanent, args.ttl_mins)?,
            LinkLifetime::OneTimeMinutes(10)
        );
        Ok(())
    }

    #[test]
    fn cli_rejects_out_of_range_ttl_mins() {
        assert!(Args::try_parse_from(["beamshift-authorize", "--ttl-mins", "0"]).is_err());
        assert!(Args::try_parse_from(["beamshift-authorize", "--ttl-mins", "-5"]).is_err());
        assert!(Args::try_parse_from(["beamshift-authorize", "--ttl-mins", "1441"]).is_err());
        assert!(matches!(
            resolve_lifetime(false, Some(0)),
            Err(AuthorizeError::InvalidTtlMinutes(0))
        ));
        assert!(matches!(
            resolve_lifetime(false, Some(1_441)),
            Err(AuthorizeError::InvalidTtlMinutes(1_441))
        ));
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
    fn cli_rejects_permanent_combined_with_ttl_mins() {
        let result =
            Args::try_parse_from(["beamshift-authorize", "--permanent", "--ttl-mins", "30"]);
        assert!(result.is_err());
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
        let (header, url) = format_output(
            "http://127.0.0.1:8787",
            &owner_link,
            &owner_secret,
            LinkLifetime::OneTimeMinutes(15),
        );
        assert!(header.contains("role: owner"));
        assert!(header.contains("label: Laptop"));
        assert!(header.contains("expires in 15 minutes"));
        assert!(url.starts_with("http://127.0.0.1:8787/auth/redeem?token="));

        let (by_name, _) = mint_access_link(store, "reviewer", None, LinkLifetime::Permanent)?;
        assert_eq!(by_name.role_id, custom.id);
        assert_eq!(by_name.role_name, "reviewer");
        assert!(!by_name.single_use);
        assert_eq!(by_name.expires_at, None);

        let id_arg = custom.id.as_i64().to_string();
        let (by_id, by_id_secret) = mint_access_link(
            store,
            &id_arg,
            Some("Phone".to_owned()),
            LinkLifetime::Permanent,
        )?;
        assert_eq!(by_id.role_id, custom.id);
        assert_eq!(by_id.label.as_deref(), Some("Phone"));
        assert!(!by_id.single_use);
        let (perm_header, _) = format_output(
            "https://beam.example",
            &by_id,
            &by_id_secret,
            LinkLifetime::Permanent,
        );
        assert!(perm_header.contains("permanent"));
        assert!(perm_header.contains("role: reviewer"));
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
        assert!(matches!(outcome, Err(AuthorizeError::RoleNotFound(_))));
        Ok(())
    }
}
