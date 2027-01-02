// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::symlink;

use axum::http::StatusCode;
use beamshift_core::access::{Permission, PermissionScope};
use beamshift_core::ledger::LedgerStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::http_tests::TestServer;

pub(super) struct HttpReply {
    pub(super) status: StatusCode,
    headers: Vec<(String, String)>,
    pub(super) body: Vec<u8>,
}

impl HttpReply {
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub(super) fn body_text(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.body)
    }
}

pub(super) async fn http_get(
    addr: SocketAddr,
    path: &str,
    cookie: Option<&str>,
) -> Result<HttpReply, Box<dyn Error>> {
    let mut stream = TcpStream::connect(addr).await?;
    let cookie_header = cookie
        .map(|value| format!("Cookie: {value}\r\n"))
        .unwrap_or_default();
    let raw_request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{cookie_header}Connection: close\r\n\r\n"
    );
    stream.write_all(raw_request.as_bytes()).await?;
    stream.flush().await?;

    let mut raw = Vec::new();
    let bytes = stream.read_to_end(&mut raw).await?;
    assert!(bytes > 0);
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    let head = std::str::from_utf8(&raw[..split])?;
    let body_part = &raw[split + 4..];

    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or("missing HTTP status line")?;
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or("missing HTTP status code")?
        .parse()?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    let decoded_body = if headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    }) {
        decode_chunked_body(body_part)?
    } else {
        body_part.to_vec()
    };
    Ok(HttpReply {
        status: StatusCode::from_u16(code)?,
        headers,
        body: decoded_body,
    })
}

fn decode_chunked_body(mut rest: &[u8]) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut out = Vec::new();
    while let Some(line_end) = rest.windows(2).position(|window| window == b"\r\n") {
        let len_hex = std::str::from_utf8(&rest[..line_end])?;
        let chunk_len = usize::from_str_radix(len_hex.trim(), 16)?;
        if chunk_len == 0 {
            break;
        }
        let after_len = &rest[line_end + 2..];
        let chunk = after_len
            .get(..chunk_len)
            .ok_or("truncated chunked HTTP body")?;
        out.extend_from_slice(chunk);
        rest = after_len
            .get(chunk_len + 2..)
            .ok_or("missing CRLF after chunk")?;
    }
    Ok(out)
}

#[tokio::test]
async fn manager_workspace_files_enforces_sandbox_csp_cache_headers_attachment_sniffing_and_nofollow()
-> Result<(), Box<dyn Error>> {
    let server = TestServer::start("beamshift-manager-files-security").await?;
    let project = server.create_project("proj-sec", "Security")?;
    let conv = server.store().create_conversation(&project)?;
    let cid = conv.id.as_i64();

    let ws = server.fixture.context.manager_vms.workspace_dir(conv.id);
    fs::create_dir_all(ws.join("attachments"))?;
    fs::write(ws.join("report.html"), "<html><script>1</script></html>")?;
    fs::write(
        ws.join("diagram.svg"),
        "\x3csvg xmlns=\"http://www.w3.org/2000/svg\" onload=\"alert(1)\"\x3e\x3c/svg\x3e",
    )?;
    fs::write(
        ws.join("attachments/payload.html"),
        "<html><script>alert(1)</script></html>",
    )?;
    fs::write(
        ws.join("attachments/evil.svg"),
        "\x3csvg onload=\"alert(1)\"\x3e\x3c/svg\x3e",
    )?;
    fs::write(
        ws.join("attachments/spoofed.png"),
        "<script>alert(1)</script>",
    )?;
    fs::write(ws.join("attachments/shot.png"), b"\x89PNG\r\n\x1a\nbody")?;
    symlink(ws.join("report.html"), ws.join("inside-link.html"))?;

    let cookie = server
        .create_role_cookie(
            "pm-read-sec",
            Permission::ProjectManagerRead,
            PermissionScope::Project(project),
        )
        .await?;
    let cookie_ref = Some(cookie.as_str());

    assert_workspace_csp_headers(server.addr, cid, cookie_ref).await?;
    assert_attachment_and_error_headers(server.addr, cid, cookie_ref).await?;
    server.finish().await
}

async fn assert_workspace_csp_headers(
    addr: SocketAddr,
    cid: i64,
    cookie_ref: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    let html_resp = http_get(
        addr,
        &format!("/api/projects/proj-sec/manager/conversations/{cid}/files/report.html"),
        cookie_ref,
    )
    .await?;
    assert_eq!(html_resp.status, StatusCode::OK);
    assert_eq!(
        html_resp.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        html_resp.header("content-security-policy"),
        Some("sandbox allow-scripts")
    );
    assert_eq!(html_resp.header("cache-control"), Some("private, no-store"));
    assert_eq!(html_resp.header("content-disposition"), None);

    let svg_resp = http_get(
        addr,
        &format!("/api/projects/proj-sec/manager/conversations/{cid}/files/diagram.svg"),
        cookie_ref,
    )
    .await?;
    assert_eq!(svg_resp.status, StatusCode::OK);
    assert_eq!(svg_resp.header("content-type"), Some("image/svg+xml"));
    assert_eq!(
        svg_resp.header("content-security-policy"),
        Some("default-src 'none'; sandbox")
    );
    assert_eq!(svg_resp.header("cache-control"), Some("private, no-store"));
    Ok(())
}

async fn assert_attachment_and_error_headers(
    addr: SocketAddr,
    cid: i64,
    cookie_ref: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    for (rel, expected_name) in [
        ("attachments/payload.html", "payload.html"),
        ("attachments/evil.svg", "evil.svg"),
        ("attachments/spoofed.png", "spoofed.png"),
    ] {
        let resp = http_get(
            addr,
            &format!("/api/projects/proj-sec/manager/conversations/{cid}/files/{rel}"),
            cookie_ref,
        )
        .await?;
        assert_eq!(resp.status, StatusCode::OK, "expected 200 for {rel}");
        assert_eq!(
            resp.header("content-type"),
            Some("application/octet-stream"),
            "expected forced octet-stream for {rel}"
        );
        assert_eq!(
            resp.header("content-security-policy"),
            Some("default-src 'none'; sandbox"),
            "expected strict sandbox CSP for {rel}"
        );
        assert_eq!(
            resp.header("cache-control"),
            Some("private, no-store"),
            "expected private no-store for {rel}"
        );
        assert!(
            resp.header("content-disposition").is_some_and(
                |disp| disp.starts_with(&format!("attachment; filename=\"{expected_name}\""))
            ),
            "expected forced attachment download for {rel}"
        );
    }

    let png_resp = http_get(
        addr,
        &format!("/api/projects/proj-sec/manager/conversations/{cid}/files/attachments/shot.png"),
        cookie_ref,
    )
    .await?;
    assert_eq!(png_resp.status, StatusCode::OK);
    assert_eq!(png_resp.header("content-type"), Some("image/png"));
    assert_eq!(
        png_resp.header("content-security-policy"),
        Some("default-src 'none'; sandbox")
    );
    assert_eq!(png_resp.header("cache-control"), Some("private, no-store"));
    assert_eq!(png_resp.header("content-disposition"), None);
    assert_eq!(png_resp.body, b"\x89PNG\r\n\x1a\nbody");

    for (rel, expected_status) in [
        ("inside-link.html", StatusCode::FORBIDDEN),
        ("missing.html", StatusCode::NOT_FOUND),
    ] {
        let resp = http_get(
            addr,
            &format!("/api/projects/proj-sec/manager/conversations/{cid}/files/{rel}"),
            cookie_ref,
        )
        .await?;
        assert_eq!(resp.status, expected_status, "unexpected status for {rel}");
        assert_eq!(
            resp.header("content-security-policy"),
            Some("default-src 'none'; sandbox")
        );
        assert_eq!(resp.header("cache-control"), Some("private, no-store"));
    }
    Ok(())
}
