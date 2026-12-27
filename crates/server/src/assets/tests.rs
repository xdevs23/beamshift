// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::PathBuf;

use axum::body::to_bytes;
use axum::extract::Query;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use uuid::Uuid;

use super::{
    AssetVersionQuery, CACHE_CONTROL_FONT, CACHE_CONTROL_IMMUTABLE, CACHE_CONTROL_NO_CACHE,
    EmbeddedAsset, EncodedVariant, FontAssetCache, SelectedEncoding, VARY_ACCEPT_ENCODING,
    embedded, embedded_response, if_none_match_matches, index, select_representation, serve_font,
    style,
};

const TEST_RAW: &[u8] = b"raw-payload";
const TEST_BR: &[u8] = b"br-payload";
const TEST_GZIP: &[u8] = b"gzip-payload";
const TEST_ETAG_IDENTITY: &str = "\"0123456789abcdef\"";
const TEST_ETAG_BR: &str = "\"0123456789abcdef-br\"";
const TEST_ETAG_GZIP: &str = "\"0123456789abcdef-gz\"";
const TEST_ASSET: EmbeddedAsset = EmbeddedAsset {
    raw: TEST_RAW,
    brotli: Some(EncodedVariant {
        body: TEST_BR,
        etag: TEST_ETAG_BR,
    }),
    gzip: Some(EncodedVariant {
        body: TEST_GZIP,
        etag: TEST_ETAG_GZIP,
    }),
    hash: "0123456789abcdef",
    etag: TEST_ETAG_IDENTITY,
};

fn headers_with(name: header::HeaderName, value: &'static str) -> HeaderMap {
    let mut map = HeaderMap::new();
    assert!(map.insert(name, HeaderValue::from_static(value)).is_none());
    map
}

fn headers_with_two(
    first_name: header::HeaderName,
    first_value: &'static str,
    second_name: header::HeaderName,
    second_value: &'static str,
) -> HeaderMap {
    let mut map = headers_with(first_name, first_value);
    assert!(
        map.insert(second_name, HeaderValue::from_static(second_value))
            .is_none()
    );
    map
}

async fn read_body_bytes(response: Response) -> Result<Vec<u8>, axum::Error> {
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    Ok(bytes.to_vec())
}

struct TempFontsDir(PathBuf);

impl TempFontsDir {
    fn create() -> Self {
        let dir = std::env::temp_dir().join(format!("beamshift-font-test-{}", Uuid::new_v4()));
        assert!(fs::create_dir_all(&dir).is_ok());
        Self(dir)
    }
}

impl Drop for TempFontsDir {
    fn drop(&mut self) {
        if fs::remove_dir_all(&self.0).is_err() {
            assert!(!self.0.exists());
        }
    }
}

#[test]
fn accept_encoding_negotiation_prefers_br_and_respects_qvalues() {
    let missing = HeaderMap::new();
    assert_eq!(
        select_representation(&TEST_ASSET, &missing),
        SelectedEncoding::Identity {
            body: TEST_RAW,
            etag: TEST_ETAG_IDENTITY,
        }
    );

    let br_and_gzip = headers_with(header::ACCEPT_ENCODING, "br, gzip");
    assert_eq!(
        select_representation(&TEST_ASSET, &br_and_gzip),
        SelectedEncoding::Encoded {
            encoding: "br",
            body: TEST_BR,
            etag: TEST_ETAG_BR,
        }
    );

    let gzip_then_br = headers_with(header::ACCEPT_ENCODING, "gzip, deflate, br");
    assert_eq!(
        select_representation(&TEST_ASSET, &gzip_then_br),
        SelectedEncoding::Encoded {
            encoding: "br",
            body: TEST_BR,
            etag: TEST_ETAG_BR,
        }
    );

    let gzip_only = headers_with(header::ACCEPT_ENCODING, "gzip, deflate");
    assert_eq!(
        select_representation(&TEST_ASSET, &gzip_only),
        SelectedEncoding::Encoded {
            encoding: "gzip",
            body: TEST_GZIP,
            etag: TEST_ETAG_GZIP,
        }
    );

    let br_rejected = headers_with(header::ACCEPT_ENCODING, "br;q=0, gzip;q=1");
    assert_eq!(
        select_representation(&TEST_ASSET, &br_rejected),
        SelectedEncoding::Encoded {
            encoding: "gzip",
            body: TEST_GZIP,
            etag: TEST_ETAG_GZIP,
        }
    );

    let br_rejected_with_wildcard = headers_with(header::ACCEPT_ENCODING, "br;q=0, *");
    assert_eq!(
        select_representation(&TEST_ASSET, &br_rejected_with_wildcard),
        SelectedEncoding::Encoded {
            encoding: "gzip",
            body: TEST_GZIP,
            etag: TEST_ETAG_GZIP,
        }
    );

    let gzip_higher_q = headers_with(header::ACCEPT_ENCODING, "br;q=0.5, gzip;q=0.9");
    assert_eq!(
        select_representation(&TEST_ASSET, &gzip_higher_q),
        SelectedEncoding::Encoded {
            encoding: "gzip",
            body: TEST_GZIP,
            etag: TEST_ETAG_GZIP,
        }
    );

    let all_rejected = headers_with(header::ACCEPT_ENCODING, "*;q=0");
    assert_eq!(
        select_representation(&TEST_ASSET, &all_rejected),
        SelectedEncoding::Identity {
            body: TEST_RAW,
            etag: TEST_ETAG_IDENTITY,
        }
    );

    let raw_only_asset = EmbeddedAsset {
        raw: TEST_RAW,
        brotli: None,
        gzip: None,
        hash: "fedcba9876543210",
        etag: "\"fedcba9876543210\"",
    };
    assert_eq!(
        select_representation(&raw_only_asset, &br_and_gzip),
        SelectedEncoding::Identity {
            body: TEST_RAW,
            etag: "\"fedcba9876543210\"",
        }
    );
}

#[test]
fn if_none_match_handles_exact_weak_list_wildcard_and_mismatch() {
    assert!(if_none_match_matches(
        &headers_with(header::IF_NONE_MATCH, "\"0123456789abcdef\""),
        TEST_ASSET.etag
    ));
    assert!(if_none_match_matches(
        &headers_with(header::IF_NONE_MATCH, "W/\"0123456789abcdef\""),
        TEST_ASSET.etag
    ));
    assert!(if_none_match_matches(
        &headers_with(
            header::IF_NONE_MATCH,
            "\"other\", W/\"0123456789abcdef\", \"third\""
        ),
        TEST_ASSET.etag
    ));
    assert!(if_none_match_matches(
        &headers_with(header::IF_NONE_MATCH, "*"),
        TEST_ASSET.etag
    ));
    assert!(!if_none_match_matches(
        &headers_with(header::IF_NONE_MATCH, "\"different\""),
        TEST_ASSET.etag
    ));
    assert!(!if_none_match_matches(&HeaderMap::new(), TEST_ASSET.etag));
}

#[tokio::test]
async fn versioned_query_controls_immutable_cache_and_not_modified() -> Result<(), axum::Error> {
    let matching = embedded_response(
        &TEST_ASSET,
        "text/css; charset=utf-8",
        Some(TEST_ASSET.hash),
        &headers_with(header::ACCEPT_ENCODING, "br, gzip"),
    );
    assert_eq!(matching.status(), StatusCode::OK);
    assert_eq!(
        matching.headers().get(header::CACHE_CONTROL),
        Some(&HeaderValue::from_static(CACHE_CONTROL_IMMUTABLE))
    );
    assert_eq!(
        matching.headers().get(header::CONTENT_ENCODING),
        Some(&HeaderValue::from_static("br"))
    );
    assert_eq!(
        matching.headers().get(header::VARY),
        Some(&HeaderValue::from_static(VARY_ACCEPT_ENCODING))
    );
    assert_eq!(
        matching.headers().get(header::ETAG),
        Some(&HeaderValue::from_static(TEST_ETAG_BR))
    );
    assert_eq!(read_body_bytes(matching).await?, TEST_BR);

    let unversioned = embedded_response(
        &TEST_ASSET,
        "text/css; charset=utf-8",
        None,
        &HeaderMap::new(),
    );
    assert_eq!(unversioned.status(), StatusCode::OK);
    assert_eq!(
        unversioned.headers().get(header::CACHE_CONTROL),
        Some(&HeaderValue::from_static(CACHE_CONTROL_NO_CACHE))
    );
    assert_eq!(
        unversioned.headers().get(header::ETAG),
        Some(&HeaderValue::from_static(TEST_ETAG_IDENTITY))
    );
    assert!(
        unversioned
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_none()
    );
    assert_eq!(read_body_bytes(unversioned).await?, TEST_RAW);

    let mismatched = embedded_response(
        &TEST_ASSET,
        "text/css; charset=utf-8",
        Some("wronghash0000000"),
        &HeaderMap::new(),
    );
    assert_eq!(mismatched.status(), StatusCode::OK);
    assert_eq!(
        mismatched.headers().get(header::CACHE_CONTROL),
        Some(&HeaderValue::from_static(CACHE_CONTROL_NO_CACHE))
    );

    let not_modified = embedded_response(
        &TEST_ASSET,
        "text/css; charset=utf-8",
        None,
        &headers_with(header::IF_NONE_MATCH, "W/\"0123456789abcdef\""),
    );
    assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        not_modified.headers().get(header::ETAG),
        Some(&HeaderValue::from_static(TEST_ETAG_IDENTITY))
    );
    assert_eq!(
        not_modified.headers().get(header::CACHE_CONTROL),
        Some(&HeaderValue::from_static(CACHE_CONTROL_NO_CACHE))
    );
    assert_eq!(
        not_modified.headers().get(header::VARY),
        Some(&HeaderValue::from_static(VARY_ACCEPT_ENCODING))
    );
    assert_eq!(read_body_bytes(not_modified).await?, [] as [u8; 0]);

    let route_response = style(
        Query(AssetVersionQuery {
            v: Some(embedded::STYLE_CSS.hash.to_owned()),
        }),
        HeaderMap::new(),
    )
    .await;
    assert_eq!(route_response.status(), StatusCode::OK);
    assert_eq!(
        route_response.headers().get(header::CACHE_CONTROL),
        Some(&HeaderValue::from_static(CACHE_CONTROL_IMMUTABLE))
    );
    Ok(())
}

#[tokio::test]
async fn per_encoding_etags_differentiate_conditional_requests() -> Result<(), axum::Error> {
    let br_not_modified = embedded_response(
        &TEST_ASSET,
        "text/css; charset=utf-8",
        Some(TEST_ASSET.hash),
        &headers_with_two(
            header::ACCEPT_ENCODING,
            "br, gzip",
            header::IF_NONE_MATCH,
            TEST_ETAG_BR,
        ),
    );
    assert_eq!(br_not_modified.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        br_not_modified.headers().get(header::ETAG),
        Some(&HeaderValue::from_static(TEST_ETAG_BR))
    );
    assert_eq!(read_body_bytes(br_not_modified).await?, [] as [u8; 0]);

    let br_with_identity_etag = embedded_response(
        &TEST_ASSET,
        "text/css; charset=utf-8",
        Some(TEST_ASSET.hash),
        &headers_with_two(
            header::ACCEPT_ENCODING,
            "br, gzip",
            header::IF_NONE_MATCH,
            TEST_ETAG_IDENTITY,
        ),
    );
    assert_eq!(br_with_identity_etag.status(), StatusCode::OK);
    assert_eq!(
        br_with_identity_etag.headers().get(header::ETAG),
        Some(&HeaderValue::from_static(TEST_ETAG_BR))
    );
    assert_eq!(read_body_bytes(br_with_identity_etag).await?, TEST_BR);

    let gzip_not_modified = embedded_response(
        &TEST_ASSET,
        "text/css; charset=utf-8",
        None,
        &headers_with_two(
            header::ACCEPT_ENCODING,
            "gzip",
            header::IF_NONE_MATCH,
            TEST_ETAG_GZIP,
        ),
    );
    assert_eq!(gzip_not_modified.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        gzip_not_modified.headers().get(header::ETAG),
        Some(&HeaderValue::from_static(TEST_ETAG_GZIP))
    );
    assert_eq!(read_body_bytes(gzip_not_modified).await?, [] as [u8; 0]);
    Ok(())
}

#[tokio::test]
async fn index_rewrites_asset_urls_and_serves_no_cache_with_etag() -> Result<(), axum::Error> {
    let response = index(HeaderMap::new()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CACHE_CONTROL),
        Some(&HeaderValue::from_static(CACHE_CONTROL_NO_CACHE))
    );
    assert_eq!(
        response.headers().get(header::ETAG),
        Some(&HeaderValue::from_static(embedded::INDEX_HTML.etag))
    );
    let body_bytes = read_body_bytes(response).await?;
    let body = String::from_utf8(body_bytes).unwrap_or_default();
    assert!(body.contains(&format!("/assets/style.css?v={}", embedded::STYLE_CSS.hash)));
    assert!(body.contains(&format!(
        "/assets/beamshift_web.js?v={}",
        embedded::WASM_JS.hash
    )));
    assert!(body.contains(&format!(
        "/assets/beamshift_web_bg.wasm?v={}",
        embedded::WASM_BG.hash
    )));

    let cached_response = index(headers_with(
        header::IF_NONE_MATCH,
        embedded::INDEX_HTML.etag,
    ))
    .await;
    assert_eq!(cached_response.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(read_body_bytes(cached_response).await?, [] as [u8; 0]);
    Ok(())
}

#[tokio::test]
async fn font_endpoint_serves_woff2_with_cache_etag_handles_io_errors_and_rejects_invalid_names()
-> Result<(), axum::Error> {
    let temp = TempFontsDir::create();
    let sample_woff2 = b"wOF2-test-font-bytes";
    assert!(
        fs::write(
            temp.0.join("IosevkaTermNerdFontMono-Regular.woff2"),
            sample_woff2
        )
        .is_ok()
    );
    assert!(fs::create_dir(temp.0.join("MonaSans.woff2")).is_ok());
    let cache = FontAssetCache::new(Some(temp.0.clone()));

    let ok_response = serve_font(
        &cache,
        "IosevkaTermNerdFontMono-Regular.woff2",
        &headers_with(header::ACCEPT_ENCODING, "br, gzip"),
    )
    .await;
    assert_eq!(ok_response.status(), StatusCode::OK);
    assert_eq!(
        ok_response.headers().get(header::CONTENT_TYPE),
        Some(&HeaderValue::from_static("font/woff2"))
    );
    assert_eq!(
        ok_response.headers().get(header::CACHE_CONTROL),
        Some(&HeaderValue::from_static(CACHE_CONTROL_FONT))
    );
    assert!(
        ok_response
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_none()
    );
    let etag_header = ok_response.headers().get(header::ETAG).cloned();
    assert!(etag_header.is_some());
    assert_eq!(read_body_bytes(ok_response).await?, sample_woff2);

    if let Some(etag_header) = etag_header {
        let mut conditional_headers = HeaderMap::new();
        assert!(
            conditional_headers
                .insert(header::IF_NONE_MATCH, etag_header.clone())
                .is_none()
        );
        let not_modified = serve_font(
            &cache,
            "IosevkaTermNerdFontMono-Regular.woff2",
            &conditional_headers,
        )
        .await;
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(not_modified.headers().get(header::ETAG), Some(&etag_header));
        assert_eq!(
            not_modified.headers().get(header::CACHE_CONTROL),
            Some(&HeaderValue::from_static(CACHE_CONTROL_FONT))
        );
        assert_eq!(read_body_bytes(not_modified).await?, [] as [u8; 0]);
    }

    let missing_allowed = serve_font(&cache, "Figtree-latin.woff2", &HeaderMap::new()).await;
    assert_eq!(missing_allowed.status(), StatusCode::NOT_FOUND);

    let missing_ext = serve_font(&cache, "Figtree-latin-ext.woff2", &HeaderMap::new()).await;
    assert_eq!(missing_ext.status(), StatusCode::NOT_FOUND);

    let io_failure = serve_font(&cache, "MonaSans.woff2", &HeaderMap::new()).await;
    assert_eq!(io_failure.status(), StatusCode::INTERNAL_SERVER_ERROR);

    for rejected in [
        "Figtree.woff2",
        "IosevkaTermNerdFontMono-Regular.ttf",
        "MonaSans.ttf",
        "../Cargo.toml",
        "unknown.woff2",
    ] {
        let not_found = serve_font(&cache, rejected, &HeaderMap::new()).await;
        assert_eq!(not_found.status(), StatusCode::NOT_FOUND, "{rejected}");
    }
    Ok(())
}

#[test]
fn build_time_web_assets_hash_is_hex_and_matches_build_info() {
    let hash = super::web_assets_hash();
    assert_eq!(hash.len(), 16);
    assert!(
        hash.bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    assert_eq!(hash, super::WEB_ASSETS_HASH);
    assert_eq!(hash, beamshift_server::build_info::WEB_ASSETS_HASH);
}
