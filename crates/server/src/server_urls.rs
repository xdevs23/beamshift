// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::time::Duration;

use crate::tls::{
    SubjectNameLookupError, TailscaleLocalApiError, discover_local_host_addresses,
    query_tailscale_cert_domains,
};

pub const TAILSCALE_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlScheme {
    Http,
    Https,
}

impl UrlScheme {
    #[must_use]
    pub const fn from_tls(tls: bool) -> Self {
        if tls { Self::Https } else { Self::Http }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }

    #[must_use]
    pub const fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
        }
    }
}

#[derive(Debug)]
pub enum TailscaleDiscoveryError {
    TimedOut,
    LocalApi(TailscaleLocalApiError),
}

impl fmt::Display for TailscaleDiscoveryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => write!(
                formatter,
                "timed out after {}s waiting for tailscaled",
                TAILSCALE_DISCOVERY_TIMEOUT.as_secs()
            ),
            Self::LocalApi(err) => write!(formatter, "{err}"),
        }
    }
}

impl Error for TailscaleDiscoveryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::LocalApi(source) => Some(source),
            Self::TimedOut => None,
        }
    }
}

#[derive(Debug)]
pub struct DiscoveredUrls {
    pub urls: Vec<String>,
    pub tailscale_domains: Vec<String>,
    pub tailscale_error: Option<TailscaleDiscoveryError>,
    pub local_error: Option<SubjectNameLookupError>,
}

pub async fn discover_tailscale_domains(
    socket_path: &Path,
) -> Result<Vec<String>, TailscaleDiscoveryError> {
    match tokio::time::timeout(
        TAILSCALE_DISCOVERY_TIMEOUT,
        query_tailscale_cert_domains(socket_path),
    )
    .await
    {
        Ok(Ok(domains)) => Ok(domains),
        Ok(Err(err)) => Err(TailscaleDiscoveryError::LocalApi(err)),
        Err(_) => Err(TailscaleDiscoveryError::TimedOut),
    }
}

pub async fn discover_server_urls(
    bound_addr: SocketAddr,
    tls_enabled: bool,
    tailscale_socket: &Path,
) -> DiscoveredUrls {
    let scheme = UrlScheme::from_tls(tls_enabled);
    let port = bound_addr.port();
    if !tls_enabled {
        if bound_addr.ip().is_unspecified() {
            let (hostname, private_ips, local_error) = match discover_local_host_addresses() {
                Ok(local) => (local.hostname, local.private_ips, None),
                Err(err) => (None, Vec::new(), Some(err)),
            };
            return DiscoveredUrls {
                urls: build_discovered_base_urls(
                    scheme,
                    port,
                    &[],
                    hostname.as_deref(),
                    &private_ips,
                ),
                tailscale_domains: Vec::new(),
                tailscale_error: None,
                local_error,
            };
        }
        return DiscoveredUrls {
            urls: vec![format_base_url(
                scheme,
                &format_ip_host(bound_addr.ip()),
                port,
            )],
            tailscale_domains: Vec::new(),
            tailscale_error: None,
            local_error: None,
        };
    }

    let (tailscale_domains, tailscale_error) =
        match discover_tailscale_domains(tailscale_socket).await {
            Ok(domains) => (domains, None),
            Err(err) => (Vec::new(), Some(err)),
        };
    let (hostname, mut private_ips, local_error) = match discover_local_host_addresses() {
        Ok(local) => (local.hostname, local.private_ips, None),
        Err(err) => (None, Vec::new(), Some(err)),
    };
    if !bound_addr.ip().is_unspecified() && !bound_addr.ip().is_loopback() {
        private_ips.push(bound_addr.ip());
    }
    let urls = build_discovered_base_urls(
        scheme,
        port,
        &tailscale_domains,
        hostname.as_deref(),
        &private_ips,
    );
    DiscoveredUrls {
        urls,
        tailscale_domains,
        tailscale_error,
        local_error,
    }
}

#[must_use]
pub fn build_discovered_base_urls(
    scheme: UrlScheme,
    port: u16,
    tailscale_domains: &[String],
    hostname: Option<&str>,
    interface_ips: &[IpAddr],
) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    let mut push_host = |host: &str| {
        let url = format_base_url(scheme, host, port);
        if seen.insert(url.to_ascii_lowercase()) {
            urls.push(url);
        }
    };

    for domain in tailscale_domains {
        push_host(domain);
    }

    push_host("127.0.0.1");
    push_host("localhost");

    if let Some(name) = hostname {
        push_host(name);
    }

    let mut ipv4 = Vec::new();
    let mut ipv6 = Vec::new();
    for &ip in interface_ips {
        match ip {
            IpAddr::V4(v4) => ipv4.push(v4),
            IpAddr::V6(v6) => ipv6.push(v6),
        }
    }
    ipv4.sort_unstable();
    ipv4.dedup();
    ipv6.sort_unstable();
    ipv6.dedup();

    for ip in ipv4 {
        push_host(&ip.to_string());
    }
    for ip in ipv6 {
        push_host(&format!("[{ip}]"));
    }

    urls
}

#[must_use]
pub fn format_ip_host(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    }
}

#[must_use]
pub fn format_base_url(scheme: UrlScheme, host: &str, port: u16) -> String {
    let scheme_name = scheme.as_str();
    if port == scheme.default_port() {
        format!("{scheme_name}://{host}")
    } else {
        format!("{scheme_name}://{host}:{port}")
    }
}

#[must_use]
pub fn format_redeem_url(base_url: &str, token: &str) -> String {
    format!("{base_url}/auth/redeem?token={token}")
}

#[cfg(test)]
mod tests {
    use std::env;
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

    use super::*;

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

    #[tokio::test]
    async fn discovers_tailscale_cert_domains_from_mock_socket_when_tls_enabled()
    -> Result<(), Box<dyn Error>> {
        let dir = env::temp_dir().join(format!("beamshift-urls-ts-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let socket_path = dir.join("tailscaled.sock");
        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let listener = UnixListener::bind(&socket_path)?;
        let router = Router::new().route(
            "/localapi/v0/status",
            get(|| async {
                (
                    StatusCode::OK,
                    r#"{"BackendState":"Running","CertDomains":["box.tailnet.ts.net.","alt.tailnet.ts.net"]}"#,
                )
            }),
        );
        let server_task = tokio::spawn(async move {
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

        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8787);
        let tls_discovered = discover_server_urls(loopback, true, &socket_path).await;
        assert!(tls_discovered.tailscale_error.is_none());
        assert!(
            tls_discovered
                .urls
                .first()
                .is_some_and(|first| first == "https://alt.tailnet.ts.net:8787")
        );
        assert!(
            tls_discovered
                .urls
                .contains(&String::from("https://box.tailnet.ts.net:8787"))
        );
        assert!(
            tls_discovered
                .urls
                .contains(&String::from("https://127.0.0.1:8787"))
        );

        let plain_discovered = discover_server_urls(loopback, false, &socket_path).await;
        assert!(plain_discovered.tailscale_error.is_none());
        assert_eq!(
            plain_discovered.urls,
            vec![String::from("http://127.0.0.1:8787")]
        );

        let missing_socket = dir.join("missing.sock");
        let fallback_discovered = discover_server_urls(loopback, true, &missing_socket).await;
        assert!(fallback_discovered.tailscale_error.is_some());
        assert!(
            fallback_discovered
                .urls
                .contains(&String::from("https://127.0.0.1:8787"))
        );

        shutdown.cancel();
        server_task.await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
