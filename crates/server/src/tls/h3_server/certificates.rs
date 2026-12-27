// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;
use std::sync::Arc;

use rustls::ServerConfig;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;

use crate::tls::tailscale::{TailscaleTlsResolver, normalize_tailscale_domain};

pub(super) struct CachedCertificateResolver {
    fallback: Arc<dyn ResolvesServerCert>,
    tailscale: TailscaleTlsResolver,
}

impl CachedCertificateResolver {
    pub(super) fn new(fallback_config: &ServerConfig, tailscale: TailscaleTlsResolver) -> Self {
        Self {
            fallback: Arc::clone(&fallback_config.cert_resolver),
            tailscale,
        }
    }
}

impl fmt::Debug for CachedCertificateResolver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CachedCertificateResolver")
            .field("fallback", &self.fallback)
            .finish_non_exhaustive()
    }
}

impl ResolvesServerCert for CachedCertificateResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let tailscale_config = client_hello
            .server_name()
            .and_then(normalize_tailscale_domain)
            .and_then(|domain| self.tailscale.cached_or_refreshing_server_config(&domain));
        match tailscale_config {
            Some(config) => config.cert_resolver.resolve(client_hello),
            None => self.fallback.resolve(client_hello),
        }
    }
}
