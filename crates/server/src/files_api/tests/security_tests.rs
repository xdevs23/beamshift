// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};

use crate::api::tests::StopVmRouteFixture;
use crate::auth_test_support::owner_session;
use crate::files_api::{ServeFileQuery, serve_project_file};

const STRICT: &str = "default-src 'none'; sandbox";

struct FilesFixture {
    route: StopVmRouteFixture,
    repo: PathBuf,
}

impl FilesFixture {
    async fn new() -> Result<Self, Box<dyn Error>> {
        let (route, tabs_changed) = StopVmRouteFixture::new("beamshift-files-security").await?;
        drop(tabs_changed);
        let repo = route.context.data_dir.join("repo");
        fs::create_dir_all(&repo)?;
        let created = route.context.store.create_project(&NewProject {
            id: ProjectId::new("proj-files"),
            name: String::from("Files"),
            root_path: repo.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id.as_str(), "proj-files");
        Ok(Self { route, repo })
    }

    async fn serve(&self, path: &str, query: ServeFileQuery) -> Result<Response, Box<dyn Error>> {
        let response = serve_project_file(
            owner_session(&self.route.context.store)?,
            Method::GET,
            HeaderMap::new(),
            State(Arc::clone(&self.route.context)),
            AxumPath((String::from("proj-files"), path.to_owned())),
            Query(query),
        )
        .await;
        assert_eq!(response.headers()[CACHE_CONTROL], "private, no-store");
        assert_eq!(response.headers()[REFERRER_POLICY], "no-referrer");
        assert_eq!(response.headers()[X_CONTENT_TYPE_OPTIONS], "nosniff");
        Ok(response)
    }
}

const fn inline() -> ServeFileQuery {
    ServeFileQuery {
        download: None,
        inline: Some(1),
    }
}

const fn download() -> ServeFileQuery {
    ServeFileQuery {
        download: Some(1),
        inline: Some(1),
    }
}

#[tokio::test]
async fn active_documents_never_run_in_the_application_origin() -> Result<(), Box<dyn Error>> {
    let fx = FilesFixture::new().await?;
    fs::write(fx.repo.join("exploit.html"), "<script>1</script>")?;
    fs::write(fx.repo.join("logo.svg"), "\x3csvg/\x3e")?;
    symlink(fx.repo.join("exploit.html"), fx.repo.join("spec.pdf"))?;

    for (path, content_type, csp) in [
        (
            "exploit.html",
            "text/html; charset=utf-8",
            "sandbox allow-scripts",
        ),
        (
            "spec.pdf",
            "text/html; charset=utf-8",
            "sandbox allow-scripts",
        ),
        ("logo.svg", "image/svg+xml", STRICT),
    ] {
        let response = fx.serve(path, ServeFileQuery::default()).await?;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()[CONTENT_TYPE], content_type, "{path}");
        assert_eq!(response.headers()[CONTENT_SECURITY_POLICY], csp, "{path}");

        let saved = fx.serve(path, download()).await?;
        assert_eq!(saved.headers()[CONTENT_TYPE], "application/octet-stream");
        assert_eq!(saved.headers()[CONTENT_SECURITY_POLICY], STRICT);
        assert!(
            saved.headers()[CONTENT_DISPOSITION]
                .to_str()?
                .starts_with("attachment; ")
        );
    }

    let missing = fx.serve("missing.html", ServeFileQuery::default()).await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(missing.headers()[CONTENT_SECURITY_POLICY], STRICT);
    Ok(())
}

#[tokio::test]
async fn inline_query_serves_text_as_plain_text_and_ignores_binary_files()
-> Result<(), Box<dyn Error>> {
    let fx = FilesFixture::new().await?;
    for name in ["lib.rs", "notes.md", "app.js", "out.json", "feed.xml"] {
        fs::write(fx.repo.join(name), "<script>1</script>")?;
        let response = fx.serve(name, inline()).await?;
        assert_eq!(response.status(), StatusCode::OK, "{name}");
        assert_eq!(
            response.headers()[CONTENT_TYPE],
            "text/plain; charset=utf-8",
            "{name}"
        );
        assert_eq!(response.headers()[CONTENT_SECURITY_POLICY], STRICT);
        assert!(
            response.headers()[CONTENT_DISPOSITION]
                .to_str()?
                .starts_with("inline; "),
            "{name}"
        );
        let body = to_bytes(response.into_body(), 1024).await?;
        assert_eq!(&body[..], b"<script>1</script>");
    }

    let plain = fx.serve("lib.rs", ServeFileQuery::default()).await?;
    assert_eq!(plain.headers()[CONTENT_TYPE], "application/octet-stream");

    fs::write(fx.repo.join("tool.bin"), [0_u8, 1, 2])?;
    let binary = fx.serve("tool.bin", inline()).await?;
    assert_eq!(binary.headers()[CONTENT_TYPE], "application/octet-stream");
    assert!(
        binary.headers()[CONTENT_DISPOSITION]
            .to_str()?
            .starts_with("attachment; ")
    );
    Ok(())
}

#[tokio::test]
async fn inline_text_over_the_preview_limit_is_refused_but_still_downloads()
-> Result<(), Box<dyn Error>> {
    let fx = FilesFixture::new().await?;
    let file = fs::File::create(fx.repo.join("huge.log"))?;
    file.set_len(super::super::MAX_PREVIEW_BYTES + 1)?;
    drop(file);

    let refused = fx.serve("huge.log", inline()).await?;
    assert_eq!(refused.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let saved = fx.serve("huge.log", download()).await?;
    assert_eq!(saved.status(), StatusCode::OK);
    Ok(())
}
