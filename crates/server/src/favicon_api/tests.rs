// SPDX-License-Identifier: AGPL-3.0-only

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use super::validate::{
    FetchScheme, ValidatedTarget, is_public_routable_ip, normalize_favicon_host,
    parse_redirect_target, sniff_favicon_content_type,
};

#[test]
fn normalizes_public_hosts_and_rejects_local_or_malformed_hosts() {
    assert_eq!(
        normalize_favicon_host("  Docs.Anthropic.COM. "),
        Some(String::from("docs.anthropic.com"))
    );
    assert_eq!(
        normalize_favicon_host("rust-lang.org"),
        Some(String::from("rust-lang.org"))
    );

    for invalid in [
        "",
        "localhost",
        "metadata.google.internal",
        "printer.local",
        "127.0.0.1",
        "169.254.169.254",
        "::1",
        "[::1]",
        "example.com:8080",
        "example.com/path",
        "user@example.com",
        "-bad.example.com",
        "bad-.example.com",
        "a..b.com",
        "demo.invalid",
        "demo.example",
        "demo.test",
        "123.456",
    ] {
        assert_eq!(
            normalize_favicon_host(invalid),
            None,
            "expected rejection for {invalid}"
        );
    }
}

#[test]
fn blocks_loopback_private_link_local_multicast_and_mapped_ips() {
    for blocked in [
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)),
        IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(240, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::BROADCAST),
        IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 1)),
        IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
        IpAddr::V6(Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1)),
        IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1)),
        IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped()),
        IpAddr::V6(Ipv4Addr::new(169, 254, 169, 254).to_ipv6_mapped()),
    ] {
        assert!(
            !is_public_routable_ip(blocked),
            "expected blocked IP {blocked}"
        );
    }

    for allowed in [
        IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
        IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111)),
    ] {
        assert!(
            is_public_routable_ip(allowed),
            "expected public IP {allowed}"
        );
    }
}

#[test]
fn sniffs_only_raster_and_ico_favicon_signatures() {
    assert_eq!(
        sniff_favicon_content_type(b"\x89PNG\r\n\x1a\nrest"),
        Some("image/png")
    );
    assert_eq!(
        sniff_favicon_content_type(&[0, 0, 1, 0, 1, 0]),
        Some("image/x-icon")
    );
    assert_eq!(sniff_favicon_content_type(b"GIF89a..."), Some("image/gif"));
    assert_eq!(
        sniff_favicon_content_type(&[0xff, 0xd8, 0xff, 0xe0]),
        Some("image/jpeg")
    );
    assert_eq!(
        sniff_favicon_content_type(b"RIFF1234WEBPdata"),
        Some("image/webp")
    );
    assert_eq!(
        sniff_favicon_content_type(b"<?xml version=\"1.0\"?><doc/>"),
        None
    );
    assert_eq!(sniff_favicon_content_type(b"<html>not found</html>"), None);
}

#[test]
fn redirect_parser_rejects_non_default_ports_credentials_and_local_hosts() {
    let base = ValidatedTarget {
        scheme: FetchScheme::Https,
        host: String::from("rust-lang.org"),
        port: 443,
        path_and_query: String::from("/favicon.ico"),
    };

    assert_eq!(
        parse_redirect_target(&base, "/static/images/favicon.png"),
        Some(ValidatedTarget {
            scheme: FetchScheme::Https,
            host: String::from("rust-lang.org"),
            port: 443,
            path_and_query: String::from("/static/images/favicon.png"),
        })
    );
    assert_eq!(
        parse_redirect_target(&base, "https://www.rust-lang.org/favicon.ico"),
        Some(ValidatedTarget {
            scheme: FetchScheme::Https,
            host: String::from("www.rust-lang.org"),
            port: 443,
            path_and_query: String::from("/favicon.ico"),
        })
    );
    assert_eq!(
        parse_redirect_target(&base, "http://127.0.0.1/favicon.ico"),
        None
    );
    assert_eq!(
        parse_redirect_target(&base, "https://rust-lang.org:8443/favicon.ico"),
        None
    );
    assert_eq!(
        parse_redirect_target(&base, "https://user:pass@rust-lang.org/favicon.ico"),
        None
    );
    assert_eq!(
        parse_redirect_target(&base, "favicon.png"),
        Some(ValidatedTarget {
            scheme: FetchScheme::Https,
            host: String::from("rust-lang.org"),
            port: 443,
            path_and_query: String::from("/favicon.png"),
        })
    );
    let nested = ValidatedTarget {
        scheme: FetchScheme::Https,
        host: String::from("rust-lang.org"),
        port: 443,
        path_and_query: String::from("/assets/icons/favicon.ico"),
    };
    assert_eq!(
        parse_redirect_target(&nested, "../app-icon.png?v=2#frag"),
        Some(ValidatedTarget {
            scheme: FetchScheme::Https,
            host: String::from("rust-lang.org"),
            port: 443,
            path_and_query: String::from("/assets/app-icon.png?v=2"),
        })
    );
    assert_eq!(parse_redirect_target(&base, "file:///etc/passwd"), None);
}
