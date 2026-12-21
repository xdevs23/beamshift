// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use nix::ifaddrs::getifaddrs;
use nix::sys::socket::SockaddrStorage;
use nix::unistd::gethostname;
use rcgen::SanType;
use rcgen::string::Ia5String;
use rustls::pki_types::DnsName;
use x509_parser::extensions::GeneralName;

const LOCALHOST: &str = "localhost";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum SubjectName {
    Dns(HostName),
    Ip(IpAddr),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct HostName(String);

impl HostName {
    pub(super) fn parse(name: &str) -> Option<Self> {
        let trimmed = name.strip_suffix('.').unwrap_or(name);
        if trimmed.is_empty()
            || trimmed.ends_with('.')
            || !trimmed
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'.')
        {
            return None;
        }
        DnsName::try_from(trimmed)
            .ok()
            .map(|valid| Self(valid.as_ref().to_ascii_lowercase()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl SubjectName {
    fn dns(name: &str) -> Option<Self> {
        HostName::parse(name).map(Self::Dns)
    }

    pub fn from_general_name(name: &GeneralName<'_>) -> Option<Self> {
        match name {
            GeneralName::DNSName(dns) => Self::dns(dns),
            GeneralName::IPAddress(octets) => ip_from_octets(octets).map(Self::Ip),
            _ => None,
        }
    }

    pub fn to_san(&self) -> Result<SanType, rcgen::Error> {
        match self {
            Self::Dns(HostName(name)) => Ia5String::try_from(name.as_str()).map(SanType::DnsName),
            Self::Ip(address) => Ok(SanType::IpAddress(*address)),
        }
    }
}

impl fmt::Display for SubjectName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dns(HostName(name)) => formatter.write_str(name),
            Self::Ip(address) => write!(formatter, "{address}"),
        }
    }
}

#[derive(Debug)]
pub enum SubjectNameLookupError {
    ReadHostname(nix::Error),
    ListInterfaces(nix::Error),
}

impl fmt::Display for SubjectNameLookupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadHostname(_) => formatter.write_str("failed to read the local hostname"),
            Self::ListInterfaces(_) => {
                formatter.write_str("failed to list local network interface addresses")
            }
        }
    }
}

impl std::error::Error for SubjectNameLookupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ReadHostname(source) | Self::ListInterfaces(source) => Some(source),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalHostAddresses {
    pub hostname: Option<String>,
    pub private_ips: Vec<IpAddr>,
}

pub fn discover_local_host_addresses() -> Result<LocalHostAddresses, SubjectNameLookupError> {
    let hostname = local_hostname_dns()?.map(|name| name.as_str().to_owned());
    let private_ips = private_interface_addresses()?;
    Ok(LocalHostAddresses {
        hostname,
        private_ips,
    })
}

pub fn collect_local_subject_names(
    bind_ip: IpAddr,
) -> Result<BTreeSet<SubjectName>, SubjectNameLookupError> {
    let loopback = [
        SubjectName::dns(LOCALHOST),
        Some(SubjectName::Ip(IpAddr::V4(Ipv4Addr::LOCALHOST))),
        Some(SubjectName::Ip(IpAddr::V6(Ipv6Addr::LOCALHOST))),
    ];
    let hostname = local_hostname_dns()?.map(SubjectName::Dns);
    let addresses = if bind_ip.is_unspecified() {
        private_interface_addresses()?
    } else {
        vec![bind_ip]
    };
    Ok(loopback
        .into_iter()
        .flatten()
        .chain(hostname)
        .chain(addresses.into_iter().map(SubjectName::Ip))
        .collect())
}

fn local_hostname_dns() -> Result<Option<HostName>, SubjectNameLookupError> {
    let hostname = gethostname().map_err(SubjectNameLookupError::ReadHostname)?;
    Ok(hostname.to_str().and_then(HostName::parse))
}

fn private_interface_addresses() -> Result<Vec<IpAddr>, SubjectNameLookupError> {
    let interfaces = getifaddrs().map_err(SubjectNameLookupError::ListInterfaces)?;
    Ok(interfaces
        .filter_map(|interface| interface.address)
        .filter_map(|address| socket_ip(&address))
        .filter(is_private_network_address)
        .collect())
}

// Globally routable addresses stay out: global IPv6 addresses include temporary privacy addresses
// (RFC 8981) that rotate daily and would force a new certificate on every rotation.
fn is_private_network_address(address: &IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4.is_private() || is_shared_address_space(*v4),
        IpAddr::V6(v6) => v6.is_unique_local(),
    }
}

// Shared address space 100.64.0.0/10 (carrier-grade NAT, also used by Tailscale), RFC 6598:
// https://www.rfc-editor.org/rfc/rfc6598#section-7 (checked 2026-12-07). `Ipv4Addr::is_shared`
// is not stable yet.
fn is_shared_address_space(address: Ipv4Addr) -> bool {
    let [first, second, ..] = address.octets();
    first == 100 && second & 0b1100_0000 == 0b0100_0000
}

fn socket_ip(address: &SockaddrStorage) -> Option<IpAddr> {
    address
        .as_sockaddr_in()
        .map(|v4| IpAddr::V4(v4.ip()))
        .or_else(|| address.as_sockaddr_in6().map(|v6| IpAddr::V6(v6.ip())))
}

fn ip_from_octets(octets: &[u8]) -> Option<IpAddr> {
    <[u8; 4]>::try_from(octets)
        .map(IpAddr::from)
        .or_else(|_| <[u8; 16]>::try_from(octets).map(IpAddr::from))
        .ok()
}
