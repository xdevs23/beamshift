// SPDX-License-Identifier: AGPL-3.0-only

mod alt_svc;
mod h3_server;
mod protocol_deadline;
mod server;
mod subject_names;
mod tailscale;

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rcgen::{
    CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, KeyPair,
    KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
};
use rustls::ServerConfig;
use rustls::crypto::ring;
use rustls::pki_types::pem::{self, PemObject};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use time::{Duration, OffsetDateTime};
use tracing::{info, warn};
use x509_parser::certificate::X509Certificate;
use x509_parser::error::X509Error;
use x509_parser::nom;
use x509_parser::prelude::FromDer;

use crate::private_files::{
    PreviousAccess, create_private_dir, read_private_file, write_private_file,
};

pub use h3_server::Http3Listener;
pub use server::serve_with_handoff;
pub use subject_names::{
    LocalHostAddresses, SubjectNameLookupError, discover_local_host_addresses,
};
use subject_names::{SubjectName, collect_local_subject_names};
pub use tailscale::{
    TailscaleLocalApiError, TailscaleSocketConfig, TailscaleTlsResolver, TailscaleTlsState,
    query_tailscale_cert_domains, resolve_tailscale_socket,
};

const TLS_DIR_NAME: &str = "tls";
const CERTIFICATE_FILE_NAME: &str = "cert.pem";
const PRIVATE_KEY_FILE_NAME: &str = "key.pem";
const CERTIFICATE_COMMON_NAME: &str = "Beamshift self-signed";

// Apple platforms reject TLS server certificates valid for more than 825 days:
// https://support.apple.com/en-us/103769 (checked 2026-12-07).
const CERTIFICATE_VALIDITY: Duration = Duration::days(825);
// Product choice: backdate so a phone whose clock runs behind the host still accepts a fresh
// certificate.
const CLOCK_SKEW_ALLOWANCE: Duration = Duration::days(1);
// Product choice: renew a month ahead so browsers never see an expired certificate between
// restarts.
const RENEWAL_MARGIN: Duration = Duration::days(30);
const HTTP_2_ALPN_ID: &[u8] = b"h2";
// ALPN protocol ID for HTTP/1.1, from the IANA "TLS Application-Layer Protocol Negotiation
// (ALPN) Protocol IDs" registry: https://www.iana.org/assignments/tls-extensiontype-values
const HTTP_1_1_ALPN_ID: &[u8] = b"http/1.1";

pub fn prepare_server_config(
    data_dir: &Path,
    bind_ip: IpAddr,
) -> Result<Arc<ServerConfig>, TlsSetupError> {
    let files = CertificateFiles::under(data_dir);
    files.create_dir()?;
    let subject_names =
        collect_local_subject_names(bind_ip).map_err(TlsSetupError::LookUpSubjectNames)?;
    let config = match files.load(&subject_names)? {
        PersistedCertificate::Usable(config) => {
            info!(
                certificate = %files.certificate.display(),
                "reusing persisted self-signed TLS certificate"
            );
            config
        }
        PersistedCertificate::Rejected(rejection) => {
            info!(
                certificate = %files.certificate.display(),
                reason = %rejection,
                "generating self-signed TLS certificate"
            );
            files.store(&generate_certificate(&subject_names)?)?;
            match files.load(&subject_names)? {
                PersistedCertificate::Usable(config) => config,
                PersistedCertificate::Rejected(rejection) => {
                    return Err(TlsSetupError::GeneratedCertificateRejected(rejection));
                }
            }
        }
    };
    Ok(Arc::new(config))
}

enum PersistedCertificate {
    Usable(ServerConfig),
    Rejected(PersistedCertificateRejection),
}

struct CertificateFiles {
    dir: PathBuf,
    certificate: PathBuf,
    private_key: PathBuf,
}

impl CertificateFiles {
    fn under(data_dir: &Path) -> Self {
        let dir = data_dir.join(TLS_DIR_NAME);
        Self {
            certificate: dir.join(CERTIFICATE_FILE_NAME),
            private_key: dir.join(PRIVATE_KEY_FILE_NAME),
            dir,
        }
    }

    fn create_dir(&self) -> Result<(), TlsSetupError> {
        let previous_access =
            create_private_dir(&self.dir).map_err(|source| TlsSetupError::CreateDirectory {
                path: self.dir.clone(),
                source,
            })?;
        warn_if_access_was_shared(&self.dir, &previous_access);
        Ok(())
    }

    fn load(
        &self,
        subject_names: &BTreeSet<SubjectName>,
    ) -> Result<PersistedCertificate, TlsSetupError> {
        let Some(private_key_pem) = read_if_present(&self.private_key, read_private_key)? else {
            return Ok(PersistedCertificate::Rejected(
                PersistedCertificateRejection::Missing(self.private_key.clone()),
            ));
        };
        let Some(certificate_pem) = read_if_present(&self.certificate, |path| fs::read(path))?
        else {
            return Ok(PersistedCertificate::Rejected(
                PersistedCertificateRejection::Missing(self.certificate.clone()),
            ));
        };
        Ok(
            match parse_server_config(&certificate_pem, &private_key_pem, subject_names) {
                Ok(config) => PersistedCertificate::Usable(config),
                Err(rejection) => PersistedCertificate::Rejected(rejection),
            },
        )
    }

    fn store(&self, generated: &GeneratedCertificate) -> Result<(), TlsSetupError> {
        for (path, pem) in [
            (&self.private_key, &generated.private_key_pem),
            (&self.certificate, &generated.certificate_pem),
        ] {
            write_private_file(path, pem.as_bytes()).map_err(|source| {
                TlsSetupError::WriteFile {
                    path: path.clone(),
                    source,
                }
            })?;
        }
        Ok(())
    }
}

fn read_if_present(
    path: &Path,
    read: impl FnOnce(&Path) -> io::Result<Vec<u8>>,
) -> Result<Option<Vec<u8>>, TlsSetupError> {
    match read(path) {
        Ok(content) => Ok(Some(content)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(TlsSetupError::ReadFile {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn read_private_key(path: &Path) -> io::Result<Vec<u8>> {
    let content = read_private_file(path)?;
    warn_if_access_was_shared(path, &content.previous_access);
    Ok(content.bytes)
}

fn warn_if_access_was_shared(path: &Path, previous_access: &PreviousAccess) {
    if let PreviousAccess::Shared { mode } = previous_access {
        warn!(
            path = %path.display(),
            previous_mode = format_args!("{mode:o}"),
            "other accounts had access to this TLS storage path, which is now restricted to its owner; \
             if another account may have copied the private key, delete the tls directory inside \
             the data directory so the next start generates a new key"
        );
    }
}

fn parse_server_config(
    certificate_pem: &[u8],
    private_key_pem: &[u8],
    subject_names: &BTreeSet<SubjectName>,
) -> Result<ServerConfig, PersistedCertificateRejection> {
    let certificate = CertificateDer::from_pem_slice(certificate_pem)
        .map_err(PersistedCertificateRejection::MalformedPem)?;
    let private_key = PrivateKeyDer::from_pem_slice(private_key_pem)
        .map_err(PersistedCertificateRejection::MalformedPem)?;
    check_still_fits(&certificate, subject_names)?;
    build_server_config(certificate, private_key)
        .map_err(PersistedCertificateRejection::RejectedByTls)
}

fn check_still_fits(
    certificate: &CertificateDer<'_>,
    subject_names: &BTreeSet<SubjectName>,
) -> Result<(), PersistedCertificateRejection> {
    let (trailing, parsed) = X509Certificate::from_der(certificate)
        .map_err(PersistedCertificateRejection::MalformedCertificate)?;
    if !trailing.is_empty() {
        return Err(PersistedCertificateRejection::TrailingData);
    }
    match parsed.validity().time_to_expiration() {
        None => return Err(PersistedCertificateRejection::NotCurrentlyValid),
        Some(remaining) if remaining < RENEWAL_MARGIN => {
            return Err(PersistedCertificateRejection::ExpiresSoon);
        }
        Some(_) => {}
    }
    let certified = certified_subject_names(&parsed)
        .map_err(PersistedCertificateRejection::MalformedSubjectNames)?;
    let missing: Vec<SubjectName> = subject_names.difference(&certified).cloned().collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(PersistedCertificateRejection::MissingSubjectNames(missing))
    }
}

fn certified_subject_names(
    certificate: &X509Certificate<'_>,
) -> Result<BTreeSet<SubjectName>, X509Error> {
    Ok(certificate
        .subject_alternative_name()?
        .map(|extension| {
            extension
                .value
                .general_names
                .iter()
                .filter_map(SubjectName::from_general_name)
                .collect()
        })
        .unwrap_or_default())
}

struct GeneratedCertificate {
    certificate_pem: String,
    private_key_pem: String,
}

fn generate_certificate(
    subject_names: &BTreeSet<SubjectName>,
) -> Result<GeneratedCertificate, TlsSetupError> {
    let key_pair =
        KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(TlsSetupError::GenerateKey)?;
    let mut distinguished_name = DistinguishedName::new();
    distinguished_name.push(DnType::CommonName, CERTIFICATE_COMMON_NAME);
    let not_before = OffsetDateTime::now_utc() - CLOCK_SKEW_ALLOWANCE;

    let mut params = CertificateParams::default();
    params.subject_alt_names = subject_names
        .iter()
        .map(SubjectName::to_san)
        .collect::<Result<_, _>>()
        .map_err(TlsSetupError::EncodeSubjectName)?;
    params.distinguished_name = distinguished_name;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.not_before = not_before;
    params.not_after = not_before + CERTIFICATE_VALIDITY;

    let certificate = params
        .self_signed(&key_pair)
        .map_err(TlsSetupError::SignCertificate)?;
    Ok(GeneratedCertificate {
        certificate_pem: certificate.pem(),
        private_key_pem: key_pair.serialize_pem(),
    })
}

fn build_server_config(
    certificate: CertificateDer<'static>,
    private_key: PrivateKeyDer<'static>,
) -> Result<ServerConfig, rustls::Error> {
    build_server_config_with_chain(vec![certificate], private_key)
}

fn build_server_config_with_chain(
    certificates: Vec<CertificateDer<'static>>,
    private_key: PrivateKeyDer<'static>,
) -> Result<ServerConfig, rustls::Error> {
    let mut config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certificates, private_key)?;
    config.alpn_protocols = vec![HTTP_2_ALPN_ID.to_vec(), HTTP_1_1_ALPN_ID.to_vec()];
    Ok(config)
}

#[derive(Debug)]
pub enum PersistedCertificateRejection {
    Missing(PathBuf),
    MalformedPem(pem::Error),
    MalformedCertificate(nom::Err<X509Error>),
    TrailingData,
    MalformedSubjectNames(X509Error),
    NotCurrentlyValid,
    ExpiresSoon,
    MissingSubjectNames(Vec<SubjectName>),
    RejectedByTls(rustls::Error),
}

impl fmt::Display for PersistedCertificateRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(path) => write!(formatter, "{} does not exist", path.display()),
            Self::MalformedPem(_) => formatter.write_str("malformed PEM file"),
            Self::MalformedCertificate(_) => formatter.write_str("malformed certificate"),
            Self::TrailingData => formatter.write_str("certificate has trailing data"),
            Self::MalformedSubjectNames(_) => {
                formatter.write_str("malformed subject alternative names")
            }
            Self::NotCurrentlyValid => formatter.write_str("certificate is not currently valid"),
            Self::ExpiresSoon => write!(
                formatter,
                "certificate expires within {} days",
                RENEWAL_MARGIN.whole_days()
            ),
            Self::MissingSubjectNames(names) => {
                formatter.write_str("certificate does not cover ")?;
                for (index, name) in names.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{name}")?;
                }
                Ok(())
            }
            Self::RejectedByTls(_) => {
                formatter.write_str("rustls rejected the certificate and key")
            }
        }
    }
}

impl Error for PersistedCertificateRejection {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::MalformedPem(source) => Some(source),
            Self::MalformedCertificate(source) => Some(source),
            Self::MalformedSubjectNames(source) => Some(source),
            Self::RejectedByTls(source) => Some(source),
            Self::Missing(_)
            | Self::TrailingData
            | Self::NotCurrentlyValid
            | Self::ExpiresSoon
            | Self::MissingSubjectNames(_) => None,
        }
    }
}

#[derive(Debug)]
pub enum TlsSetupError {
    LookUpSubjectNames(SubjectNameLookupError),
    GenerateKey(rcgen::Error),
    EncodeSubjectName(rcgen::Error),
    SignCertificate(rcgen::Error),
    CreateDirectory { path: PathBuf, source: io::Error },
    ReadFile { path: PathBuf, source: io::Error },
    WriteFile { path: PathBuf, source: io::Error },
    GeneratedCertificateRejected(PersistedCertificateRejection),
}

impl fmt::Display for TlsSetupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LookUpSubjectNames(_) => {
                formatter.write_str("failed to list the names this host is reachable under")
            }
            Self::GenerateKey(_) => formatter.write_str("failed to generate a TLS private key"),
            Self::EncodeSubjectName(_) => {
                formatter.write_str("failed to encode a certificate subject name")
            }
            Self::SignCertificate(_) => {
                formatter.write_str("failed to sign the self-signed TLS certificate")
            }
            Self::CreateDirectory { path, .. } => {
                write!(formatter, "failed to create {}", path.display())
            }
            Self::ReadFile { path, .. } => write!(formatter, "failed to read {}", path.display()),
            Self::WriteFile { path, .. } => write!(formatter, "failed to write {}", path.display()),
            Self::GeneratedCertificateRejected(_) => {
                formatter.write_str("the freshly generated TLS certificate cannot be served")
            }
        }
    }
}

impl Error for TlsSetupError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::LookUpSubjectNames(source) => Some(source),
            Self::GenerateKey(source)
            | Self::EncodeSubjectName(source)
            | Self::SignCertificate(source) => Some(source),
            Self::CreateDirectory { source, .. }
            | Self::ReadFile { source, .. }
            | Self::WriteFile { source, .. } => Some(source),
            Self::GeneratedCertificateRejected(source) => Some(source),
        }
    }
}
