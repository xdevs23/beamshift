// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;

use beamshift_contracts::MAX_INLINE_IMAGE_BYTES;
use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use uuid::Uuid;

use super::cache::{DraftRenderCache, MAX_CACHED_DRAFT_DIRS};
use super::chromium::resolve_chromium_binary;
use super::loopback::LoopbackDraftServer;
use super::states::{merge_state_lists, parse_declared_states_from_html};
use super::{
    ChromiumDraftRenderer, DraftHtmlRenderer, DraftRenderError, DraftRenderLayout,
    DraftRenderRequest, DraftRenderTheme, MAX_HTML_DRAFT_BYTES, RenderedDraftImage,
    parse_png_dimensions, sha256_hex,
};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn synthetic_png(width: u32, height: u32, payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(24 + payload.len());
    bytes.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    bytes.extend_from_slice(&13_u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

async fn http_get_raw(port: u16, path: &str) -> Result<String, std::io::Error> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await?;
    let mut buf = Vec::new();
    let bytes_read = stream.read_to_end(&mut buf).await?;
    assert_eq!(bytes_read, buf.len());
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[test]
fn closed_enum_layout_and_theme_parsing_rejects_arbitrary_values() {
    assert_eq!(
        DraftRenderLayout::from_str("desktop"),
        Ok(DraftRenderLayout::Desktop)
    );
    assert_eq!(
        DraftRenderLayout::from_str("mobile"),
        Ok(DraftRenderLayout::Mobile)
    );
    assert_eq!(DraftRenderLayout::Desktop.viewport(), (1920, 960));
    assert_eq!(DraftRenderLayout::Mobile.viewport(), (390, 844));
    assert!(!DraftRenderLayout::Desktop.is_mobile());
    assert!(DraftRenderLayout::Mobile.is_mobile());

    for bad in ["tablet", "1920x960", "DESKTOP", "", "wide"] {
        assert!(DraftRenderLayout::from_str(bad).is_err());
    }

    assert_eq!(
        DraftRenderTheme::from_str("dark"),
        Ok(DraftRenderTheme::Dark)
    );
    assert_eq!(
        DraftRenderTheme::from_str("light"),
        Ok(DraftRenderTheme::Light)
    );
    assert_eq!(DraftRenderTheme::default(), DraftRenderTheme::Dark);

    for bad in ["system", "sepia", "DARK", ""] {
        assert!(DraftRenderTheme::from_str(bad).is_err());
    }
}

#[test]
fn png_dimension_parser_validates_ihdr_and_rejects_corrupt_bytes() {
    let valid = synthetic_png(1920, 960, b"rest");
    assert_eq!(parse_png_dimensions(&valid), Some((1920, 960)));
    assert_eq!(parse_png_dimensions(b"not a png"), None);
    assert_eq!(parse_png_dimensions(&synthetic_png(0, 960, b"")), None);
    assert_eq!(parse_png_dimensions(&synthetic_png(1920, 0, b"")), None);
    assert_eq!(parse_png_dimensions(&valid[..16]), None);
}

#[test]
fn html_state_parser_reads_declared_json_states_and_deduplicates() {
    let array_html = br#"
        <!doctype html>
        <html>
        <head>
          <script id="other" type="application/json">["ignored"]</script>
          <script type="application/json" id="beamshift-draft-states">
            [" empty ", "loading", "active", "empty", "", "error"]
          </script>
        </head>
        <body></body>
        </html>
    "#;
    assert_eq!(
        parse_declared_states_from_html(array_html),
        vec!["empty", "loading", "active", "error"]
    );

    let obj_html = br#"
        <SCRIPT ID='beamshift-draft-states' TYPE='application/json; charset=utf-8'>
          {"states": ["default", "modal-open"]}
        </SCRIPT>
    "#;
    assert_eq!(
        parse_declared_states_from_html(obj_html),
        vec!["default", "modal-open"]
    );

    assert!(parse_declared_states_from_html(b"<html><body>No states</body></html>").is_empty());
    assert_eq!(
        merge_state_lists(
            vec![String::from("a"), String::from("b")],
            vec![String::from(" b "), String::from("c")],
        ),
        vec!["a", "b", "c"]
    );
}

#[test]
fn disk_cache_round_trips_keyed_states_and_rejects_oversized_or_corrupt_pngs()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-draft-cache")?;
    let cache = DraftRenderCache::new(&dir.path);
    let content_sha = sha256_hex(b"<!doctype html><h1>Cached</h1>");

    assert_ne!(
        DraftRenderCache::state_cache_hash(None),
        DraftRenderCache::state_cache_hash(Some("default"))
    );
    assert_ne!(
        DraftRenderCache::state_cache_hash(Some("empty")),
        DraftRenderCache::state_cache_hash(Some("error"))
    );

    let desktop_img = RenderedDraftImage {
        layout: DraftRenderLayout::Desktop,
        theme: DraftRenderTheme::Dark,
        state: Some(String::from("active")),
        width: 1920,
        height: 1120,
        png_bytes: synthetic_png(1920, 1120, b"desktop-active"),
    };
    cache.write_image(&content_sha, &desktop_img)?;
    cache.write_states(
        &content_sha,
        DraftRenderLayout::Desktop,
        DraftRenderTheme::Dark,
        &[String::from("empty"), String::from("active")],
    )?;

    let loaded_img = cache.read_image(
        &content_sha,
        DraftRenderLayout::Desktop,
        DraftRenderTheme::Dark,
        Some("active"),
    )?;
    assert_eq!(loaded_img, Some(desktop_img));
    assert_eq!(
        cache.read_image(
            &content_sha,
            DraftRenderLayout::Mobile,
            DraftRenderTheme::Dark,
            Some("active"),
        )?,
        None
    );
    assert_eq!(
        cache.read_states(
            &content_sha,
            DraftRenderLayout::Desktop,
            DraftRenderTheme::Dark,
        )?,
        Some(vec![String::from("empty"), String::from("active")])
    );
    assert_eq!(
        cache.read_states(
            &content_sha,
            DraftRenderLayout::Mobile,
            DraftRenderTheme::Dark,
        )?,
        None
    );

    let oversized_len = usize::try_from(MAX_INLINE_IMAGE_BYTES)? + 1;
    let oversized_img = RenderedDraftImage {
        layout: DraftRenderLayout::Mobile,
        theme: DraftRenderTheme::Dark,
        state: None,
        width: 390,
        height: 844,
        png_bytes: synthetic_png(390, 844, &vec![0xAB; oversized_len]),
    };
    assert!(cache.write_image(&content_sha, &oversized_img).is_err());
    assert!(
        !cache
            .image_path(
                &content_sha,
                DraftRenderLayout::Mobile,
                DraftRenderTheme::Dark,
                None,
            )
            .exists()
    );

    let corrupt_path = cache.image_path(
        &content_sha,
        DraftRenderLayout::Desktop,
        DraftRenderTheme::Light,
        None,
    );
    fs::write(&corrupt_path, b"corrupt-non-png-data")?;
    assert_eq!(
        cache.read_image(
            &content_sha,
            DraftRenderLayout::Desktop,
            DraftRenderTheme::Light,
            None,
        )?,
        None
    );
    Ok(())
}

#[test]
fn disk_cache_evicts_oldest_directories_past_limit() -> Result<(), Box<dyn Error>> {
    let evict_dir = TempDirGuard::new("beamshift-draft-cache-evict")?;
    let evict_cache = DraftRenderCache::new(&evict_dir.path);
    let total_entries = MAX_CACHED_DRAFT_DIRS + 4;
    for idx in 0..total_entries {
        let sha = format!("entry-{idx:04}");
        let entry_dir = evict_cache.content_dir(&sha);
        fs::create_dir_all(&entry_dir)?;
        let ts = Timespec {
            tv_sec: 1_700_000_000 + i64::try_from(idx)?,
            tv_nsec: 0,
        };
        utimensat(
            CWD,
            &entry_dir,
            &Timestamps {
                last_access: ts,
                last_modification: ts,
            },
            AtFlags::empty(),
        )?;
    }

    let newest_sha = String::from("entry-newest");
    let newest_img = RenderedDraftImage {
        layout: DraftRenderLayout::Desktop,
        theme: DraftRenderTheme::Dark,
        state: None,
        width: 1920,
        height: 960,
        png_bytes: synthetic_png(1920, 960, b"newest"),
    };
    evict_cache.write_image(&newest_sha, &newest_img)?;

    let remaining_dirs: Vec<String> = fs::read_dir(evict_dir.path.join("draft-renders"))?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(remaining_dirs.len(), MAX_CACHED_DRAFT_DIRS);
    assert!(evict_cache.content_dir(&newest_sha).exists());
    assert!(!evict_cache.content_dir("entry-0000").exists());
    assert!(!evict_cache.content_dir("entry-0001").exists());
    Ok(())
}

#[tokio::test]
async fn loopback_server_enforces_token_csp_and_font_allowlist() -> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-draft-loopback")?;
    let fonts_dir = dir.path.join("fonts");
    fs::create_dir_all(&fonts_dir)?;
    fs::write(fonts_dir.join("MonaSans.woff2"), b"fake-woff2-bytes")?;
    fs::write(fonts_dir.join("secret.txt"), b"top-secret")?;

    let server =
        LoopbackDraftServer::start(b"<!doctype html><h1>Hello</h1>".to_vec(), Some(fonts_dir))
            .await?;
    let url = server.draft_url();
    let token_path = url
        .strip_prefix(&format!("http://127.0.0.1:{}", server.port()))
        .ok_or("unexpected draft_url prefix")?;

    let ok_resp = http_get_raw(server.port(), token_path).await?;
    assert!(ok_resp.starts_with("HTTP/1.1 200 OK"));
    assert!(ok_resp.contains("content-security-policy: default-src 'none'"));
    assert!(ok_resp.contains("<h1>Hello</h1>"));

    let wrong_token = http_get_raw(server.port(), "/wrong-token/draft.html").await?;
    assert!(wrong_token.starts_with("HTTP/1.1 404 Not Found"));

    let font_ok = http_get_raw(server.port(), "/assets/fonts/MonaSans.woff2").await?;
    assert!(font_ok.starts_with("HTTP/1.1 200 OK"));
    assert!(font_ok.contains("fake-woff2-bytes"));

    let font_blocked = http_get_raw(server.port(), "/assets/fonts/secret.txt").await?;
    assert!(font_blocked.starts_with("HTTP/1.1 404 Not Found"));

    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn renderer_serves_cache_hits_rejects_oversized_html_and_unknown_states_without_chromium()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-draft-renderer-cache")?;
    let html = b"<!doctype html><h1>Cached Screen</h1>";
    let sha = sha256_hex(html);
    let cache = DraftRenderCache::new(&dir.path);

    let desktop = RenderedDraftImage {
        layout: DraftRenderLayout::Desktop,
        theme: DraftRenderTheme::Dark,
        state: None,
        width: 1920,
        height: 960,
        png_bytes: synthetic_png(1920, 960, b"desk"),
    };
    let mobile = RenderedDraftImage {
        layout: DraftRenderLayout::Mobile,
        theme: DraftRenderTheme::Dark,
        state: None,
        width: 390,
        height: 844,
        png_bytes: synthetic_png(390, 844, b"mob"),
    };
    cache.write_image(&sha, &desktop)?;
    cache.write_image(&sha, &mobile)?;
    cache.write_states(
        &sha,
        DraftRenderLayout::Desktop,
        DraftRenderTheme::Dark,
        &[String::from("empty"), String::from("active")],
    )?;
    cache.write_states(
        &sha,
        DraftRenderLayout::Mobile,
        DraftRenderTheme::Dark,
        &[String::from("empty"), String::from("active")],
    )?;

    let renderer = ChromiumDraftRenderer::new(&dir.path, None);
    let batch = renderer
        .render_html(DraftRenderRequest {
            html_bytes: html,
            layouts: vec![DraftRenderLayout::Desktop, DraftRenderLayout::Mobile],
            theme: DraftRenderTheme::Dark,
            state: None,
        })
        .await?;
    assert_eq!(batch.renders, vec![desktop, mobile]);
    assert_eq!(batch.available_states, vec!["empty", "active"]);

    let unknown = renderer
        .render_html(DraftRenderRequest {
            html_bytes: html,
            layouts: vec![DraftRenderLayout::Desktop],
            theme: DraftRenderTheme::Dark,
            state: Some("bogus"),
        })
        .await;
    assert!(matches!(
        unknown,
        Err(DraftRenderError::UnknownState { requested, available })
            if requested == "bogus" && available == vec!["empty", "active"]
    ));

    let blank = renderer
        .render_html(DraftRenderRequest {
            html_bytes: html,
            layouts: vec![DraftRenderLayout::Desktop],
            theme: DraftRenderTheme::Dark,
            state: Some("   "),
        })
        .await;
    assert!(matches!(blank, Err(DraftRenderError::BlankState)));

    let oversized_html = vec![b'a'; usize::try_from(MAX_HTML_DRAFT_BYTES)? + 1];
    let oversized_res = renderer
        .render_html(DraftRenderRequest {
            html_bytes: &oversized_html,
            layouts: vec![DraftRenderLayout::Desktop],
            theme: DraftRenderTheme::Dark,
            state: None,
        })
        .await;
    assert!(matches!(
        oversized_res,
        Err(DraftRenderError::HtmlOversized { size_bytes }) if size_bytes == MAX_HTML_DRAFT_BYTES + 1
    ));
    Ok(())
}

#[tokio::test]
async fn real_chromium_renders_html_draft_when_available() -> Result<(), Box<dyn Error>> {
    if resolve_chromium_binary(None).is_none() {
        return Ok(());
    }
    let dir = TempDirGuard::new("beamshift-draft-real-chromium")?;
    let html = br#"<!doctype html>
<html>
<head>
<style>
  body { margin: 0; background: #111; color: #eee; min-height: 100vh; }
  @media (prefers-color-scheme: light) {
    body { background: #fff; color: #111; }
  }
</style>
<script type="application/json" id="beamshift-draft-states">["active", "error"]</script>
</head>
<body>
  <div data-draft-chrome>Toolbar hidden in capture</div>
  <main id="app">Active View</main>
  <script>
    window.__beamshiftDraft = {
      getStates: () => ["active", "error"],
      setState: (name) => { document.getElementById('app').textContent = 'State: ' + name; }
    };
  </script>
</body>
</html>"#;

    let renderer = ChromiumDraftRenderer::new(&dir.path, None);
    let batch = renderer
        .render_html(DraftRenderRequest {
            html_bytes: html,
            layouts: vec![DraftRenderLayout::Desktop, DraftRenderLayout::Mobile],
            theme: DraftRenderTheme::Light,
            state: Some("error"),
        })
        .await?;
    assert_eq!(batch.renders.len(), 2);
    assert_eq!(batch.renders[0].width, 1920);
    assert!(batch.renders[0].height >= 960);
    assert_eq!(batch.renders[1].width, 390);
    assert!(batch.renders[1].height >= 844);
    assert_eq!(batch.available_states, vec!["active", "error"]);
    Ok(())
}
