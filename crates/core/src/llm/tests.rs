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

    let twelve = SecretString::new("123456789012");
    assert_eq!(twelve.masked_preview(), "****");

    let thirteen = SecretString::new("1234567890123");
    assert_eq!(thirteen.masked_preview(), "123...0123");

    let unicode_short = SecretString::new("🔑αβγδεζηθ🔐");
    assert_eq!(format!("{unicode_short:?}"), "[REDACTED]");
    assert_eq!(unicode_short.masked_preview(), "****");

    let unicode_long = SecretString::new("🔑αβγδεζηθικλ🔐");
    assert_eq!(unicode_long.masked_preview(), "🔑αβ...ικλ🔐");
}

#[test]
fn base_url_validates_host_rejects_secrets_and_redacts_errors() -> Result<(), ProviderConfigError> {
    let normalized = NormalizedBaseUrl::parse("  https://openrouter.ai/api/v1/  ")?;
    assert_eq!(normalized.as_str(), "https://openrouter.ai/api/v1");
    assert_eq!(
        NormalizedBaseUrl::parse("http://[::1]:8080/v1/")?.as_str(),
        "http://[::1]:8080/v1"
    );
    assert_eq!(
        NormalizedBaseUrl::parse("https://openrouter.ai/")?.as_str(),
        "https://openrouter.ai"
    );

    for invalid_url in [
        "https://openrouter.ai/api/v1///",
        "https://openrouter.ai//v1",
        "https://openrouter.ai/api//v1",
        "https://openrouter.ai/api/./v1",
        "https://openrouter.ai/api/../v1",
        "https://openrouter.ai/api/%2f/v1",
        "https://openrouter.ai/api/%2F/v1",
        "https://openrouter.ai/api/%5c/v1",
        "https://openrouter.ai/api/%2e%2e/v1",
        "http://127.0.0.1:0/v1",
        "http://[::1]:0/v1",
    ] {
        assert_eq!(
            NormalizedBaseUrl::parse(invalid_url),
            Err(ProviderConfigError::InvalidBaseUrlCharacter),
            "expected invalid base URL: {invalid_url}"
        );
    }

    assert_eq!(
        NormalizedBaseUrl::parse("ftp://user:topsecret@example.com"),
        Err(ProviderConfigError::UnsupportedBaseUrlScheme)
    );
    assert_eq!(
        NormalizedBaseUrl::parse("https://bad host/v1"),
        Err(ProviderConfigError::InvalidBaseUrlCharacter)
    );
    assert_eq!(
        NormalizedBaseUrl::parse("https:///"),
        Err(ProviderConfigError::MissingBaseUrlHost)
    );
    assert_eq!(
        NormalizedBaseUrl::parse("http:///"),
        Err(ProviderConfigError::MissingBaseUrlHost)
    );
    assert_eq!(
        NormalizedBaseUrl::parse("https:///api/v1"),
        Err(ProviderConfigError::MissingBaseUrlHost)
    );
    assert_eq!(
        NormalizedBaseUrl::parse("https://:8080/v1"),
        Err(ProviderConfigError::MissingBaseUrlHost)
    );

    let userinfo_err = NormalizedBaseUrl::parse("https://alice:supersecret@api.example.com/v1")
        .err()
        .ok_or(ProviderConfigError::EmptyBaseUrl)?;
    assert_eq!(userinfo_err, ProviderConfigError::BaseUrlContainsUserinfo);
    assert!(!format!("{userinfo_err}").contains("supersecret"));
    assert!(!format!("{userinfo_err:?}").contains("supersecret"));

    let query_err = NormalizedBaseUrl::parse("https://api.example.com/v1?api_key=leakme")
        .err()
        .ok_or(ProviderConfigError::EmptyBaseUrl)?;
    assert_eq!(
        query_err,
        ProviderConfigError::BaseUrlContainsQueryOrFragment
    );
    assert!(!format!("{query_err}").contains("leakme"));
    assert!(!format!("{query_err:?}").contains("leakme"));

    assert_eq!(
        NormalizedBaseUrl::parse("https://api.example.com/v1#frag"),
        Err(ProviderConfigError::BaseUrlContainsQueryOrFragment)
    );
    Ok(())
}

#[test]
fn headers_reject_control_bytes_and_credential_names_and_redact_debug()
-> Result<(), ProviderConfigError> {
    let header = ProviderHeader::try_new("HTTP-Referer", "https://beamshift.local")?;
    let debug = format!("{header:?}");
    assert!(debug.contains("HTTP-Referer"));
    assert!(debug.contains("[REDACTED]"));
    assert!(!debug.contains("https://beamshift.local"));

    assert!(ProviderHeader::try_new("Bad Header", "value").is_err());
    assert!(ProviderHeader::try_new("X-Test", "line1\r\nline2").is_err());
    assert!(ProviderHeader::try_new("X-Test", "tab\tvalue").is_err());
    assert!(ProviderHeader::try_new("X-Test", "esc\x1bvalue").is_err());
    assert!(ProviderHeader::try_new("X-Test", "del\x7fvalue").is_err());

    for reserved in [
        "Authorization",
        "authorization",
        "Proxy-Authorization",
        "X-Api-Key",
        "api-key",
        "Cookie",
        "Set-Cookie",
        "Host",
        "Content-Length",
        "Transfer-Encoding",
        "Connection",
        "TE",
        "Trailer",
        "Upgrade",
        "Keep-Alive",
        "Proxy-Connection",
        "Accept",
        "Content-Type",
        "User-Agent",
        "Forwarded",
        "X-Forwarded-For",
        "x-forwarded-host",
        "X-Forwarded-Proto",
    ] {
        assert_eq!(
            ProviderHeader::try_new(reserved, "secret"),
            Err(ProviderConfigError::ReservedHeaderName {
                name: reserved.to_owned(),
            })
        );
    }
    Ok(())
}
