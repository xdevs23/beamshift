// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::io;

use axum::body::Body;
use axum::http::header::{
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, CONTENT_TYPE,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use beamshift_confined_fs::ConfinedDir;
use beamshift_contracts::is_safe_inline_image;
use serde::Deserialize;
use tokio::fs::File as TokioFile;
use tokio::task;
use tokio_util::io::ReaderStream;

use crate::attachment_media::sniff_file_media_type;
use crate::files_api::encode_segment;
use crate::http_ranges::set_header;

const ATTACHMENT_STREAM_CHUNK_BYTES: usize = 64 * 1024;
const SANDBOX_CSP: &str = "default-src 'none'; sandbox";
const PRIVATE_NO_STORE: &str = "private, no-store";

#[derive(Debug, Default, Deserialize)]
pub struct AttachmentDownloadQuery {
    #[serde(default)]
    pub download: Option<String>,
}

impl AttachmentDownloadQuery {
    #[must_use]
    pub fn force_download(&self) -> bool {
        self.download.as_deref().is_some_and(parse_download_flag)
    }
}

#[must_use]
pub fn parse_download_flag(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
}

#[derive(Debug)]
pub enum ServeConfinedAttachmentError {
    InvalidName,
    NotFound,
    Io(io::Error),
}

impl fmt::Display for ServeConfinedAttachmentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => formatter.write_str("invalid attachment filename"),
            Self::NotFound => formatter.write_str("attachment not found"),
            Self::Io(err) => err.fmt(formatter),
        }
    }
}

impl Error for ServeConfinedAttachmentError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::InvalidName | Self::NotFound => None,
        }
    }
}

struct OpenedAttachment {
    file: TokioFile,
    size_bytes: u64,
    media_type: &'static str,
}

pub async fn serve_confined_attachment(
    dir: ConfinedDir,
    storage_name: String,
    display_name: Option<String>,
    force_download: bool,
) -> Result<Response, ServeConfinedAttachmentError> {
    let open_name = storage_name.clone();
    let opened = task::spawn_blocking(move || open_and_sniff_attachment(&dir, &open_name))
        .await
        .map_err(|err| ServeConfinedAttachmentError::Io(io::Error::other(err)))??;

    let inline = !force_download && is_safe_inline_image(opened.media_type);
    let disposition_name = display_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(&storage_name);

    let mut headers = HeaderMap::new();
    set_header(
        &mut headers,
        CONTENT_TYPE,
        HeaderValue::from_static(opened.media_type),
    );
    set_header(
        &mut headers,
        X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    set_header(
        &mut headers,
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(SANDBOX_CSP),
    );
    set_header(
        &mut headers,
        CACHE_CONTROL,
        HeaderValue::from_static(PRIVATE_NO_STORE),
    );
    if let Ok(len_val) = HeaderValue::from_str(&opened.size_bytes.to_string()) {
        set_header(&mut headers, CONTENT_LENGTH, len_val);
    }
    set_header(
        &mut headers,
        CONTENT_DISPOSITION,
        safe_content_disposition(inline, disposition_name),
    );

    let stream = ReaderStream::with_capacity(opened.file, ATTACHMENT_STREAM_CHUNK_BYTES);
    Ok((StatusCode::OK, headers, Body::from_stream(stream)).into_response())
}

fn open_and_sniff_attachment(
    dir: &ConfinedDir,
    storage_name: &str,
) -> Result<OpenedAttachment, ServeConfinedAttachmentError> {
    let mut file = match dir.open_regular_file_nofollow(OsStr::new(storage_name)) {
        Ok(Some(file)) => file,
        Ok(None) => return Err(ServeConfinedAttachmentError::NotFound),
        Err(err) if err.kind() == io::ErrorKind::InvalidInput => {
            return Err(ServeConfinedAttachmentError::InvalidName);
        }
        Err(err) => return Err(ServeConfinedAttachmentError::Io(err)),
    };
    let size_bytes = file
        .metadata()
        .map_err(ServeConfinedAttachmentError::Io)?
        .len();
    let media_type =
        sniff_file_media_type(&mut file, storage_name).map_err(ServeConfinedAttachmentError::Io)?;
    Ok(OpenedAttachment {
        file: TokioFile::from_std(file),
        size_bytes,
        media_type,
    })
}

fn safe_content_disposition(inline: bool, filename: &str) -> HeaderValue {
    let disposition = if inline { "inline" } else { "attachment" };
    let ascii_fallback: String = filename
        .chars()
        .filter(|ch| ch.is_ascii_graphic() && !matches!(ch, '"' | '\\' | '/' | ';'))
        .collect();
    let fallback = if ascii_fallback.is_empty() {
        "download"
    } else {
        ascii_fallback.as_str()
    };
    let encoded_utf8 = encode_segment(filename);
    let formatted =
        format!("{disposition}; filename=\"{fallback}\"; filename*=UTF-8''{encoded_utf8}");
    HeaderValue::from_str(&formatted)
        .unwrap_or_else(|_| HeaderValue::from_static(if inline { "inline" } else { "attachment" }))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use axum::body::to_bytes;
    use axum::http::header::{
        CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_SECURITY_POLICY, CONTENT_TYPE,
        X_CONTENT_TYPE_OPTIONS,
    };
    use beamshift_confined_fs::ConfinedDir;
    use uuid::Uuid;

    use super::{
        AttachmentDownloadQuery, ServeConfinedAttachmentError, parse_download_flag,
        serve_confined_attachment,
    };

    #[test]
    fn parses_download_query_flag_consistently() {
        for truthy in ["1", "true", "TRUE", "True", " 1 ", " true "] {
            assert!(parse_download_flag(truthy), "expected {truthy} truthy");
            assert!(
                AttachmentDownloadQuery {
                    download: Some(truthy.to_owned()),
                }
                .force_download()
            );
        }
        for falsy in ["", "0", "false", "FALSE", "2", "yes", "no"] {
            assert!(!parse_download_flag(falsy), "expected {falsy} falsy");
            assert!(
                !AttachmentDownloadQuery {
                    download: Some(falsy.to_owned()),
                }
                .force_download()
            );
        }
        assert!(!AttachmentDownloadQuery::default().force_download());
    }

    #[tokio::test]
    async fn serves_safe_raster_inline_and_forces_attachment_for_svg_and_download_flag()
    -> Result<(), std::io::Error> {
        let root = std::env::temp_dir().join(format!("beamshift-att-serve-{}", Uuid::new_v4()));
        fs::create_dir_all(&root)?;
        fs::write(root.join("shot.png"), b"\x89PNG\r\n\x1a\npayload")?;
        fs::write(
            root.join("evil.svg"),
            b"\x3csvg onload=alert(1)\x3e\x3c/svg\x3e",
        )?;
        fs::write(root.join("spoofed.png"), b"<script>alert(1)</script>")?;
        symlink(root.join("shot.png"), root.join("link.png"))?;

        let dir = ConfinedDir::open_nofollow(&root).map_err(std::io::Error::other)?;
        let resp = serve_confined_attachment(dir, String::from("shot.png"), None, false)
            .await
            .map_err(std::io::Error::other)?;
        assert_eq!(resp.headers()[CONTENT_TYPE], "image/png");
        assert_eq!(resp.headers()[X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(
            resp.headers()[CONTENT_SECURITY_POLICY],
            "default-src 'none'; sandbox"
        );
        assert_eq!(resp.headers()[CACHE_CONTROL], "private, no-store");
        assert!(
            resp.headers()[CONTENT_DISPOSITION]
                .to_str()
                .map_err(std::io::Error::other)?
                .starts_with("inline; ")
        );
        let body = to_bytes(resp.into_body(), 1024)
            .await
            .map_err(std::io::Error::other)?;
        assert_eq!(&body[..], b"\x89PNG\r\n\x1a\npayload");

        let dir = ConfinedDir::open_nofollow(&root).map_err(std::io::Error::other)?;
        let dl_resp = serve_confined_attachment(
            dir,
            String::from("shot.png"),
            Some(String::from("my \"shot\";\r\n.png")),
            true,
        )
        .await
        .map_err(std::io::Error::other)?;
        let disp = dl_resp.headers()[CONTENT_DISPOSITION]
            .to_str()
            .map_err(std::io::Error::other)?;
        assert!(disp.starts_with("attachment; "));
        assert!(!disp.contains('\r'));
        assert!(!disp.contains('\n'));

        let dir = ConfinedDir::open_nofollow(&root).map_err(std::io::Error::other)?;
        let svg_resp = serve_confined_attachment(dir, String::from("evil.svg"), None, false)
            .await
            .map_err(std::io::Error::other)?;
        assert!(
            svg_resp.headers()[CONTENT_DISPOSITION]
                .to_str()
                .map_err(std::io::Error::other)?
                .starts_with("attachment; ")
        );
        assert_eq!(svg_resp.headers()[CONTENT_TYPE], "application/octet-stream");

        let dir = ConfinedDir::open_nofollow(&root).map_err(std::io::Error::other)?;
        let spoof_resp = serve_confined_attachment(dir, String::from("spoofed.png"), None, false)
            .await
            .map_err(std::io::Error::other)?;
        assert!(
            spoof_resp.headers()[CONTENT_DISPOSITION]
                .to_str()
                .map_err(std::io::Error::other)?
                .starts_with("attachment; ")
        );

        let dir = ConfinedDir::open_nofollow(&root).map_err(std::io::Error::other)?;
        assert!(matches!(
            serve_confined_attachment(dir, String::from("../secret"), None, false).await,
            Err(ServeConfinedAttachmentError::InvalidName)
        ));

        let dir = ConfinedDir::open_nofollow(&root).map_err(std::io::Error::other)?;
        assert!(matches!(
            serve_confined_attachment(dir, String::from("link.png"), None, false).await,
            Err(ServeConfinedAttachmentError::NotFound)
        ));

        fs::remove_dir_all(&root)?;
        Ok(())
    }
}
