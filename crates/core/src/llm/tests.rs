// SPDX-License-Identifier: AGPL-3.0-only

use super::{NormalizedBaseUrl, ProviderConfigError, ProviderHeader, SecretString};

#[test]
fn secret_string_redacts_display_and_debug_and_masks_utf8_safely() {
    let ascii = SecretString::new("sk-1234567890abcd");
    assert_eq!(format!("{ascii}"), "[REDACTED]");
    assert_eq!(format!("{ascii:?}"), "[REDACTED]");
    assert_eq!(ascii.expose_secret(), "sk-1234567890abcd");
    assert_eq!(ascii.masked_preview(), "sk-...abcd");

    let short = SecretString::new("abc");
    assert_eq!(short.masked_preview(), "****");

    let medium = SecretString::new("123456");
    assert_eq!(medium.masked_preview(), "1****6");

    let unicode = SecretString::new("🔑αβγδεζηθ🔐");
    assert_eq!(format!("{unicode:?}"), "[REDACTED]");
    assert_eq!(unicode.masked_preview(), "🔑αβ...ζηθ🔐");
}

#[test]
fn base_url_and_headers_validate_strictly() {
    let normalized = NormalizedBaseUrl::parse("  https://openrouter.ai/api/v1///  ");
    assert_eq!(
        normalized.as_ref().map(NormalizedBaseUrl::as_str),
        Ok("https://openrouter.ai/api/v1")
    );
    assert_eq!(
        NormalizedBaseUrl::parse("ftp://example.com"),
        Err(ProviderConfigError::UnsupportedBaseUrlScheme {
            url: String::from("ftp://example.com"),
        })
    );
    assert_eq!(
        NormalizedBaseUrl::parse("https://bad host/v1"),
        Err(ProviderConfigError::InvalidBaseUrlCharacter {
            url: String::from("https://bad host/v1"),
        })
    );

    assert!(ProviderHeader::try_new("HTTP-Referer", "https://beamshift.local").is_ok());
    assert!(ProviderHeader::try_new("Bad Header", "value").is_err());
    assert!(ProviderHeader::try_new("X-Test", "line1\r\nline2").is_err());
}
