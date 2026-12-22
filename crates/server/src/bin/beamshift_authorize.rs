// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::env;
use std::error::Error;
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use beamshift_core::access::SEEDED_OWNER_ROLE_NAME;
use beamshift_server::DEFAULT_SERVER_PORT;
use beamshift_server::access_links::{
    MAX_TTL_MINS, MIN_TTL_MINS, format_authorize_output, mint_access_link, resolve_lifetime,
};
use beamshift_server::server_urls::{
    TailscaleDiscoveryError as SharedTailscaleDiscoveryError, UrlScheme, discover_server_urls,
    format_base_url,
};
use beamshift_server::tls::{SubjectNameLookupError, resolve_tailscale_socket};
use beamshift_store::SqliteStore;
use clap::Parser;

const URL_ENV_VAR: &str = "BEAMSHIFT_URL";

#[derive(Debug, Parser)]
#[command(name = "beamshift-authorize", version)]
struct Args {
    #[arg(long)]
    data_dir: Option<PathBuf>,
    #[arg(long)]
    url: Option<String>,
    #[arg(long, conflicts_with = "url")]
    port: Option<u16>,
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
    #[arg(long, requires = "tls")]
    tailscale_socket: Option<PathBuf>,
}

#[derive(Debug)]
enum TailscaleDiscoveryError {
    Runtime(io::Error),
    Discovery(SharedTailscaleDiscoveryError),
}

impl fmt::Display for TailscaleDiscoveryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Runtime(err) => write!(formatter, "failed to start async runtime: {err}"),
            Self::Discovery(err) => write!(formatter, "{err}"),
        }
    }
}

impl Error for TailscaleDiscoveryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Runtime(source) => Some(source),
            Self::Discovery(source) => Some(source),
        }
    }
}

#[derive(Debug)]
struct ResolvedBaseUrls {
    urls: Vec<String>,
    tailscale_notice: Option<TailscaleDiscoveryError>,
    local_notice: Option<SubjectNameLookupError>,
}

#[derive(Debug, PartialEq, Eq)]
enum UrlConfigError {
    TlsWithUrlEnv,
    PortWithUrlEnv,
}

impl std::fmt::Display for UrlConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TlsWithUrlEnv => write!(
                formatter,
                "--tls cannot be combined with {URL_ENV_VAR}. Put the https:// address in {URL_ENV_VAR} or unset it."
            ),
            Self::PortWithUrlEnv => write!(
                formatter,
                "--port cannot be combined with {URL_ENV_VAR}. Include the port in {URL_ENV_VAR} or unset it."
            ),
        }
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    let data_dir = args.data_dir.unwrap_or_else(default_data_dir);
    let resolved = match resolve_base_urls(
        args.url.as_deref(),
        env_non_empty(URL_ENV_VAR).as_deref(),
        args.tls,
        args.port,
        args.tailscale_socket.as_deref(),
    ) {
        Ok(resolved) => resolved,
        Err(err) => {
            eprintln!("beamshift-authorize: {err}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(notice) = resolved.tailscale_notice {
        eprintln!("beamshift-authorize: note: Tailscale HTTPS domain discovery failed: {notice}");
    }
    if let Some(notice) = resolved.local_notice {
        eprintln!("beamshift-authorize: note: local host address discovery failed: {notice}");
    }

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

    let (header, redeem_urls) = format_authorize_output(&resolved.urls, &link, &secret, lifetime);
    println!("{header}");
    for url in redeem_urls {
        println!("{url}");
    }
    ExitCode::SUCCESS
}

fn resolve_base_urls(
    cli_url: Option<&str>,
    env_url: Option<&str>,
    tls: bool,
    port: Option<u16>,
    tailscale_socket: Option<&Path>,
) -> Result<ResolvedBaseUrls, UrlConfigError> {
    if let Some(url) = cli_url {
        return Ok(ResolvedBaseUrls {
            urls: vec![url.trim_end_matches('/').to_owned()],
            tailscale_notice: None,
            local_notice: None,
        });
    }
    if let Some(url) = env_url {
        if tls {
            return Err(UrlConfigError::TlsWithUrlEnv);
        }
        if port.is_some() {
            return Err(UrlConfigError::PortWithUrlEnv);
        }
        return Ok(ResolvedBaseUrls {
            urls: vec![url.trim_end_matches('/').to_owned()],
            tailscale_notice: None,
            local_notice: None,
        });
    }

    let scheme = UrlScheme::from_tls(tls);
    let target_port = port.unwrap_or(DEFAULT_SERVER_PORT);
    if !tls {
        return Ok(ResolvedBaseUrls {
            urls: vec![format_base_url(scheme, "127.0.0.1", target_port)],
            tailscale_notice: None,
            local_notice: None,
        });
    }

    let socket = resolve_tailscale_socket(tailscale_socket);
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            return Ok(ResolvedBaseUrls {
                urls: vec![format_base_url(scheme, "127.0.0.1", target_port)],
                tailscale_notice: Some(TailscaleDiscoveryError::Runtime(err)),
                local_notice: None,
            });
        }
    };
    let discovered = runtime.block_on(discover_server_urls(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), target_port),
        tls,
        &socket.path,
    ));
    Ok(ResolvedBaseUrls {
        urls: discovered.urls,
        tailscale_notice: discovered
            .tailscale_error
            .map(TailscaleDiscoveryError::Discovery),
        local_notice: discovered.local_error,
    })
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
    use std::net::{Ipv4Addr, Ipv6Addr};

    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;
    use hyper::server::conn::http1;
    use hyper_util::rt::TokioIo;
    use hyper_util::service::TowerToHyperService;
    use tokio::net::UnixListener;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use beamshift_core::access::AccessStore;
    use beamshift_server::access_links::{LinkLifetime, MintAccessLinkError, resolve_role};
    use beamshift_server::server_urls::build_discovered_base_urls;

    use super::*;

    impl Error for UrlConfigError {}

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
        assert_eq!(args.port, None);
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
            Err(MintAccessLinkError::InvalidTtlMinutes(0))
        ));
        assert!(matches!(
            resolve_lifetime(false, Some(1_441)),
            Err(MintAccessLinkError::InvalidTtlMinutes(1_441))
        ));
    }

    #[test]
    fn cli_rejects_conflicting_url_and_port_or_tls() {
        assert!(
            Args::try_parse_from([
                "beamshift-authorize",
                "--url",
                "https://beam.example",
                "--port",
                "9000"
            ])
            .is_err()
        );
        assert!(
            Args::try_parse_from([
                "beamshift-authorize",
                "--url",
                "https://beam.example",
                "--tls"
            ])
            .is_err()
        );
        assert!(
            Args::try_parse_from([
                "beamshift-authorize",
                "--tailscale-socket",
                "/tmp/tailscaled.sock"
            ])
            .is_err()
        );
        assert!(
            Args::try_parse_from([
                "beamshift-authorize",
                "--tls",
                "--tailscale-socket",
                "/tmp/tailscaled.sock"
            ])
            .is_ok()
        );
    }

    #[test]
    fn without_tls_emits_loopback_only_http_url() -> Result<(), Box<dyn Error>> {
        let default_port = resolve_base_urls(None, None, false, None, None)?;
        assert_eq!(
            default_port.urls,
            vec![format!("http://127.0.0.1:{DEFAULT_SERVER_PORT}")]
        );
        assert!(default_port.tailscale_notice.is_none());
        assert!(default_port.local_notice.is_none());

        let custom_port = resolve_base_urls(None, None, false, Some(9090), None)?;
        assert_eq!(
            custom_port.urls,
            vec![String::from("http://127.0.0.1:9090")]
        );
        assert!(custom_port.tailscale_notice.is_none());
        assert!(custom_port.local_notice.is_none());
        Ok(())
    }

    #[test]
    fn explicit_url_and_env_url_preserve_single_url_and_conflict_checks()
    -> Result<(), Box<dyn Error>> {
        let cli_resolved =
            resolve_base_urls(Some("https://beam.example/"), None, false, None, None)?;
        assert_eq!(
            cli_resolved.urls,
            vec![String::from("https://beam.example")]
        );
        assert!(cli_resolved.tailscale_notice.is_none());

        let env_resolved =
            resolve_base_urls(None, Some("http://10.0.0.5:9000/"), false, None, None)?;
        assert_eq!(
            env_resolved.urls,
            vec![String::from("http://10.0.0.5:9000")]
        );
        assert!(env_resolved.tailscale_notice.is_none());

        assert!(matches!(
            resolve_base_urls(None, Some("http://10.0.0.5:9000"), true, None, None),
            Err(UrlConfigError::TlsWithUrlEnv)
        ));
        assert!(matches!(
            resolve_base_urls(None, Some("http://10.0.0.5:9000"), false, Some(9001), None),
            Err(UrlConfigError::PortWithUrlEnv)
        ));
        Ok(())
    }

    #[test]
    fn builds_deduplicated_multi_urls_with_tailscale_first_and_ipv6_brackets() {
        let urls = build_discovered_base_urls(
            UrlScheme::Https,
            8787,
            &[
                String::from("box.tailnet.ts.net"),
                String::from("BOX.tailnet.ts.net"),
            ],
            Some("workstation"),
            &[
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
                IpAddr::V4(Ipv4Addr::new(100, 64, 0, 12)),
                IpAddr::V6(Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 1)),
                IpAddr::V4(Ipv4Addr::new(100, 64, 0, 12)),
            ],
        );
        assert_eq!(
            urls,
            vec![
                String::from("https://box.tailnet.ts.net:8787"),
                String::from("https://127.0.0.1:8787"),
                String::from("https://localhost:8787"),
                String::from("https://workstation:8787"),
                String::from("https://100.64.0.12:8787"),
                String::from("https://192.168.1.20:8787"),
                String::from("https://[fd7a:115c:a1e0::1]:8787"),
            ]
        );
        assert_eq!(
            format_base_url(UrlScheme::Https, "box.tailnet.ts.net", 443),
            "https://box.tailnet.ts.net"
        );
        assert_eq!(
            format_base_url(UrlScheme::Http, "127.0.0.1", 80),
            "http://127.0.0.1"
        );
    }

    #[test]
    fn discovers_tailscale_cert_domains_from_mock_socket_when_tls_enabled()
    -> Result<(), Box<dyn Error>> {
        let dir = env::temp_dir().join(format!("beamshift-auth-ts-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let socket_path = dir.join("tailscaled.sock");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let listener = runtime.block_on(async { UnixListener::bind(&socket_path) })?;
        let router = Router::new().route(
            "/localapi/v0/status",
            get(|| async {
                (
                    StatusCode::OK,
                    r#"{"BackendState":"Running","CertDomains":["box.tailnet.ts.net.","alt.tailnet.ts.net"]}"#,
                )
            }),
        );
        let server_task = runtime.spawn(async move {
            loop {
                tokio::select! {
                    () = server_shutdown.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else {
                            break;
                        };
                        let app = router.clone();
                        let served = http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), TowerToHyperService::new(app))
                            .await;
                        if let Err(err) = served {
                            eprintln!("mock status server error: {err}");
                        }
                    }
                }
            }
        });

        let tls_resolved = resolve_base_urls(None, None, true, Some(8787), Some(&socket_path))?;
        assert!(tls_resolved.tailscale_notice.is_none());
        assert!(
            tls_resolved
                .urls
                .first()
                .is_some_and(|first| first == "https://alt.tailnet.ts.net:8787")
        );
        assert!(
            tls_resolved
                .urls
                .contains(&String::from("https://box.tailnet.ts.net:8787"))
        );
        assert!(
            tls_resolved
                .urls
                .contains(&String::from("https://127.0.0.1:8787"))
        );

        let plain_resolved = resolve_base_urls(None, None, false, Some(8787), Some(&socket_path))?;
        assert!(plain_resolved.tailscale_notice.is_none());
        assert_eq!(
            plain_resolved.urls,
            vec![String::from("http://127.0.0.1:8787")]
        );

        let missing_socket = dir.join("missing.sock");
        let fallback_resolved =
            resolve_base_urls(None, None, true, Some(8787), Some(&missing_socket))?;
        assert!(fallback_resolved.tailscale_notice.is_some());
        assert!(
            fallback_resolved
                .urls
                .contains(&String::from("https://127.0.0.1:8787"))
        );

        shutdown.cancel();
        runtime.block_on(server_task)?;
        fs::remove_dir_all(&dir)?;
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
        let (header, urls) = format_authorize_output(
            &[String::from("http://127.0.0.1:8787")],
            &owner_link,
            &owner_secret,
            LinkLifetime::OneTimeMinutes(15),
        );
        assert!(header.contains("role: owner"));
        assert!(header.contains("label: Laptop"));
        assert!(header.contains("expires in 15 minutes"));
        assert_eq!(urls.len(), 1);
        assert!(urls[0].starts_with("http://127.0.0.1:8787/auth/redeem?token="));

        let (multi_header, multi_urls) = format_authorize_output(
            &[
                String::from("https://box.tailnet.ts.net:8787"),
                String::from("https://127.0.0.1:8787"),
            ],
            &owner_link,
            &owner_secret,
            LinkLifetime::OneTimeMinutes(15),
        );
        assert!(multi_header.contains("Open one of these one-time links"));
        assert_eq!(multi_urls.len(), 2);
        assert!(multi_urls[0].starts_with("https://box.tailnet.ts.net:8787/auth/redeem?token="));
        assert!(multi_urls[1].starts_with("https://127.0.0.1:8787/auth/redeem?token="));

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
        let (perm_header, _) = format_authorize_output(
            &[String::from("https://beam.example")],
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
        assert!(matches!(outcome, Err(MintAccessLinkError::RoleNotFound(_))));
        Ok(())
    }
}
