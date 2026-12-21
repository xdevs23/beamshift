// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use beamshift_guest_wire::{
    HEADER_FILE_PATH, HEADER_FILE_SIZE, HEADER_FILE_STATUS, VmFilePollCommand,
};
use beamshift_http_range::{ByteRangeSpec, ConditionalRange};
use serde_json::Value;

use crate::mcp_client::{
    IncomingId, McpConfig, classify_incoming_id, post_mcp_json, write_jsonrpc_error,
};
use crate::vm_file_read::ExactLengthReader;
use crate::vm_file_receive::receive_file_from_bridge_in;
use crate::vm_telemetry::parse_vm_resources_json;
use crate::{
    ClipboardConfig, ShimError, TrimTrailingNewlineReader, UploadFileName, VmFileCommand,
    VmFileRequest, VmFileWriteRequest, VmReadMode, join_url, join_vm_files_url,
    parse_vm_file_command, percent_encode, poll_vm_file_command, stream_file_to_bridge, stream_get,
    stream_post, validate_bridge_credentials, write_stderr_line,
};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct RemoveFileOnDrop(PathBuf);

impl RemoveFileOnDrop {
    fn path(&self) -> &Path {
        &self.0
    }
}

struct RemoveDirOnDrop(PathBuf);

impl RemoveDirOnDrop {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.0)
            && err.kind() != io::ErrorKind::NotFound
        {
            write_stderr_line(format_args!(
                "test cleanup failed for {}: {err}",
                self.0.display()
            ));
        }
    }
}

pub(crate) fn join_mock_server(
    handle: thread::JoinHandle<Result<(), io::Error>>,
    label: &str,
) -> Result<(), io::Error> {
    match handle.join() {
        Ok(res) => res,
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("non-string panic payload");
            Err(io::Error::other(format!("{label} panicked: {detail}")))
        }
    }
}

impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_file(&self.0)
            && err.kind() != io::ErrorKind::NotFound
        {
            write_stderr_line(format_args!(
                "test cleanup failed for {}: {err}",
                self.0.display()
            ));
        }
    }
}

fn unique_test_suffix() -> String {
    let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}_{seq}", std::process::id())
}

pub(crate) struct CapturedHttpRequest {
    pub(crate) head: String,
    body: Vec<u8>,
}

impl CapturedHttpRequest {
    fn header_value(&self, name: &str) -> Option<&str> {
        self.head.lines().skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    fn has_header(&self, name: &str) -> bool {
        self.header_value(name).is_some()
    }
}

pub(crate) fn read_http_request(stream: &mut TcpStream) -> Result<CapturedHttpRequest, io::Error> {
    let mut raw = Vec::new();
    let mut chunk = [0_u8; 1024];
    let header_end = loop {
        if let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF before end of HTTP headers",
            ));
        }
        raw.extend_from_slice(&chunk[..n]);
    };

    let head = String::from_utf8(raw[..header_end].to_vec())
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let mut body = raw[header_end..].to_vec();

    let content_length = head.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim().eq_ignore_ascii_case("content-length") {
            value.trim().parse::<usize>().ok()
        } else {
            None
        }
    });
    let is_chunked = head.lines().skip(1).any(|line| {
        let Some((key, value)) = line.split_once(':') else {
            return false;
        };
        key.trim().eq_ignore_ascii_case("transfer-encoding")
            && value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
    });

    if let Some(expected_len) = content_length {
        while body.len() < expected_len {
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF before Content-Length bytes arrived",
                ));
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(expected_len);
    } else if is_chunked {
        while !body.windows(5).any(|window| window == b"0\r\n\r\n") {
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
    }

    Ok(CapturedHttpRequest { head, body })
}

fn trim_with_chunk_size(input: &[u8], chunk_size: usize) -> Result<Vec<u8>, io::Error> {
    let mut cursor = Cursor::new(input);
    let mut reader = TrimTrailingNewlineReader::new(&mut cursor);
    let mut out = Vec::new();
    let mut buf = vec![0_u8; chunk_size];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

#[test]
fn trim_trailing_newline_handles_all_chunk_sizes() -> Result<(), io::Error> {
    let cases: &[(&[u8], &[u8])] = &[
        (b"", b""),
        (b"\n", b""),
        (b"\r\n", b""),
        (b"\r", b"\r"),
        (b"a", b"a"),
        (b"a\n", b"a"),
        (b"a\r\n", b"a"),
        (b"a\r\n\r\n", b"a\r\n"),
        (b"hello\n\n", b"hello\n"),
        (b"hello world", b"hello world"),
        (b"line1\r\nline2\r\n", b"line1\r\nline2"),
    ];
    for &(input, expected) in cases {
        for chunk_size in [1, 2, 3, 7, 64] {
            let actual = trim_with_chunk_size(input, chunk_size)?;
            assert_eq!(actual, expected);
        }
    }
    Ok(())
}

#[test]
fn percent_encode_preserves_unreserved_and_encodes_reserved_bytes() {
    assert_eq!(percent_encode("AZaz09-_.~"), "AZaz09-_.~");
    assert_eq!(
        percent_encode("text/plain; charset=utf-8"),
        "text%2Fplain%3B%20charset%3Dutf-8"
    );
    assert_eq!(
        percent_encode("caf\u{00e9} + 100%"),
        "caf%C3%A9%20%2B%20100%25"
    );
}

#[test]
fn validate_bridge_credentials_accepts_http_and_rejects_invalid() -> Result<(), ShimError> {
    let (url, token) =
        validate_bridge_credentials("http://host.internal:4242/api/clipboard/", "tok-123")?;
    assert_eq!(url, "http://host.internal:4242/api/clipboard");
    assert_eq!(token, "tok-123");

    let (ipv6_url, ipv6_token) = validate_bridge_credentials("http://[::1]:8080/api/mcp", "tok")?;
    assert_eq!(ipv6_url, "http://[::1]:8080/api/mcp");
    assert_eq!(ipv6_token, "tok");

    assert!(validate_bridge_credentials("https://host.internal/api/clipboard", "tok").is_err());
    assert!(validate_bridge_credentials("http:///api/clipboard", "tok").is_err());
    assert!(validate_bridge_credentials("http://host.internal/api/clipboard", "").is_err());
    assert!(validate_bridge_credentials("http://host.internal/api/clipboard", "a\r\nb").is_err());
    Ok(())
}

#[test]
fn url_joining_maps_clipboard_to_vm_files() {
    assert_eq!(
        join_url("http://host.internal:4242/api/clipboard/", "/paste"),
        "http://host.internal:4242/api/clipboard/paste"
    );
    assert_eq!(
        join_vm_files_url("http://host.internal:4242/api/clipboard", "/poll"),
        "http://host.internal:4242/api/vm-files/poll"
    );
    assert_eq!(
        join_vm_files_url("http://host.internal:4242/api/clipboard/", "/stat/id1"),
        "http://host.internal:4242/api/vm-files/stat/id1"
    );
}

#[test]
fn parse_vm_file_command_converts_wire_variants() -> Result<(), ShimError> {
    let read_cmd = parse_vm_file_command(VmFilePollCommand::Read {
        request_id: String::from("r1"),
        path: String::from("/tmp/a.txt"),
        max_bytes: Some(String::from("4096")),
        head_only: false,
        range: Some(String::from("10-20")),
        if_range_etag: Some(String::from("\"etag1\"")),
        if_none_match: Some(String::from("\"etag0\"")),
    })?;
    let VmFileCommand::Read(read_req) = read_cmd else {
        return Err(ShimError::Protocol {
            detail: String::from("expected Read command"),
        });
    };
    assert_eq!(read_req.max_bytes, Some(4096));
    assert_eq!(
        read_req.mode,
        VmReadMode::Get {
            range: Some(ConditionalRange {
                spec: ByteRangeSpec::FromStart {
                    start: 10,
                    end: Some(20),
                },
                if_range_etag: Some(String::from("\"etag1\"")),
            }),
        }
    );

    let head_cmd = parse_vm_file_command(VmFilePollCommand::Read {
        request_id: String::from("r2"),
        path: String::from("/tmp/a.txt"),
        max_bytes: None,
        head_only: true,
        range: Some(String::from("0-5")),
        if_range_etag: None,
        if_none_match: None,
    })?;
    assert!(matches!(
        head_cmd,
        VmFileCommand::Read(req) if req.mode == VmReadMode::Head
    ));

    let bad_write = parse_vm_file_command(VmFilePollCommand::Write {
        request_id: String::from("w1"),
        filename: String::from("../escape"),
    });
    assert!(bad_write.is_err());

    let ok_write = parse_vm_file_command(VmFilePollCommand::Write {
        request_id: String::from("w2"),
        filename: String::from("report_01.txt"),
    })?;
    assert!(
        matches!(ok_write, VmFileCommand::Write(req) if req.filename.as_str() == "report_01.txt")
    );
    Ok(())
}

#[test]
fn parse_vm_resources_json_extracts_memory_and_rw_store() {
    let sample = r#"{
        "memory": { "launched": 4294967296, "heldBack": 536870912, "available": 2147483648 },
        "filesInMemory": { "used": 67108864 },
        "disks": [
            { "path": "/tmp", "used": 100, "size": 200 },
            { "path": "/nix/.rw-store", "used": 1048576, "size": 8388608 }
        ]
    }"#;
    let parsed = parse_vm_resources_json(sample);
    assert_eq!(parsed.mem_launched, Some(4_294_967_296));
    assert_eq!(parsed.balloon_held, Some(536_870_912));
    assert_eq!(parsed.vm_available, Some(2_147_483_648));
    assert_eq!(parsed.tmpfs, Some(67_108_864));
    assert_eq!(parsed.store_used, Some(1_048_576));
    assert_eq!(parsed.store_total, Some(8_388_608));

    let null_memory = r#"{
        "memory": null,
        "filesInMemory": { "used": 4096 },
        "disks": [
            { "path": "/nix/.rw-store", "used": 1024, "size": 2048 }
        ]
    }"#;
    let partial_null = parse_vm_resources_json(null_memory);
    assert_eq!(partial_null.mem_launched, None);
    assert_eq!(partial_null.balloon_held, None);
    assert_eq!(partial_null.vm_available, None);
    assert_eq!(partial_null.tmpfs, Some(4096));
    assert_eq!(partial_null.store_used, Some(1024));
    assert_eq!(partial_null.store_total, Some(2048));

    let mixed_types = r#"{
        "memory": { "launched": 1.5, "heldBack": 512, "available": 1024 },
        "filesInMemory": { "used": "not-a-number" },
        "disks": [
            null,
            "unexpected",
            { "path": "/nix/.rw-store", "used": -5, "size": 8388608 }
        ]
    }"#;
    let partial_mixed = parse_vm_resources_json(mixed_types);
    assert_eq!(partial_mixed.mem_launched, None);
    assert_eq!(partial_mixed.balloon_held, Some(512));
    assert_eq!(partial_mixed.vm_available, Some(1024));
    assert_eq!(partial_mixed.tmpfs, None);
    assert_eq!(partial_mixed.store_used, None);
    assert_eq!(partial_mixed.store_total, Some(8_388_608));

    let malformed = parse_vm_resources_json("{not json");
    assert_eq!(malformed.mem_launched, None);
    assert_eq!(malformed.store_used, None);
}

#[test]
fn mcp_classify_id_and_write_error_preserve_raw_id_bytes() -> Result<(), Box<dyn std::error::Error>>
{
    let verbatim_cases = [
        (
            r#"{"jsonrpc":"2.0","id":"abc","method":"ping"}"#,
            r#""abc""#,
        ),
        (r#"{"jsonrpc":"2.0","id":42,"method":"ping"}"#, "42"),
        (r#"{"jsonrpc":"2.0","id":1e2,"method":"ping"}"#, "1e2"),
        (r#"{"jsonrpc":"2.0","id":1.0,"method":"ping"}"#, "1.0"),
        (
            r#"{"jsonrpc":"2.0","id":999999999999999999999999999999999999,"method":"ping"}"#,
            "999999999999999999999999999999999999",
        ),
        (r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#, "null"),
    ];
    for (input, expected_raw) in verbatim_cases {
        let IncomingId::Scalar(raw_id) = classify_incoming_id(input) else {
            return Err(io::Error::other(format!("expected scalar id for {input}")).into());
        };
        assert_eq!(raw_id.get(), expected_raw);

        let mut buf = Vec::new();
        write_jsonrpc_error(&mut buf, Some(&raw_id), -32000, "line1\n\"quoted\"")?;
        let line = std::str::from_utf8(&buf)?;
        assert!(line.ends_with('\n'));
        assert!(line.contains(&format!(r#""id":{expected_raw},"#)));
        let parsed: Value = serde_json::from_str(line.trim_end())?;
        assert_eq!(parsed["jsonrpc"], "2.0");
        assert_eq!(parsed["error"]["code"], -32000);
        assert_eq!(parsed["error"]["message"], "line1\n\"quoted\"");
    }

    assert_eq!(
        classify_incoming_id(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
        IncomingId::Notification
    );
    assert_eq!(
        classify_incoming_id(r#"{"jsonrpc":"2.0","id":{"nested":1},"method":"ping"}"#),
        IncomingId::Malformed
    );
    assert_eq!(
        classify_incoming_id(r#"{"jsonrpc":"2.0","id":[1,2],"method":"ping"}"#),
        IncomingId::Malformed
    );
    assert_eq!(
        classify_incoming_id(r#"{"jsonrpc":"2.0","id":true,"method":"ping"}"#),
        IncomingId::Malformed
    );
    assert_eq!(classify_incoming_id("[7]"), IncomingId::Malformed);
    assert_eq!(
        classify_incoming_id(r#"["abc","x"]"#),
        IncomingId::Malformed
    );
    assert_eq!(classify_incoming_id("not json"), IncomingId::Malformed);

    let mut null_buf = Vec::new();
    write_jsonrpc_error(&mut null_buf, None, -32600, "too long")?;
    let null_line = std::str::from_utf8(&null_buf)?;
    assert!(null_line.contains(r#""id":null,"#));
    Ok(())
}

#[test]
fn ureq_client_streams_clipboard_and_polls_vm_commands() -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;

    let server = thread::spawn(move || -> Result<(), io::Error> {
        let (mut s1, peer1) = listener.accept()?;
        assert!(peer1.ip().is_loopback());
        let req1 = read_http_request(&mut s1)?;
        assert!(req1.head.starts_with("GET /api/clipboard/paste "));
        s1.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
        )?;

        let (mut s2, peer2) = listener.accept()?;
        assert!(peer2.ip().is_loopback());
        let req2 = read_http_request(&mut s2)?;
        assert!(req2.head.starts_with("POST /api/clipboard/copy "));
        assert_eq!(req2.body, b"5\r\nhello\r\n0\r\n\r\n");
        s2.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;

        let (mut s3, peer3) = listener.accept()?;
        assert!(peer3.ip().is_loopback());
        let req3 = read_http_request(&mut s3)?;
        assert!(req3.head.starts_with("GET /api/vm-files/poll "));
        let body = r#"{"action":"telemetry","request_id":"tel-99"}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s3.write_all(resp.as_bytes())?;
        Ok(())
    });

    let config = ClipboardConfig {
        base_url: format!("http://{addr}/api/clipboard"),
        token: String::from("test-token"),
    };

    let mut out = Vec::new();
    let outcome = stream_get(&config, "/paste", &mut out)?;
    assert_eq!(out, b"hello");
    assert_eq!(outcome.content_type, "text/plain; charset=utf-8");
    assert_eq!(outcome.bytes_written, 5);
    assert_eq!(outcome.last_byte, Some(b'o'));

    let mut payload = Cursor::new(b"hello\r\n".to_vec());
    stream_post(&config, "/copy", "text/plain", &mut payload, true)?;

    let polled = poll_vm_file_command(&config)?;
    assert_eq!(
        polled,
        Some(VmFileCommand::Telemetry {
            request_id: String::from("tel-99")
        })
    );

    join_mock_server(server, "mock HTTP server thread")?;
    Ok(())
}

#[test]
fn stream_file_to_bridge_sends_explicit_content_length_and_exact_bytes()
-> Result<(), Box<dyn std::error::Error>> {
    let payload = b"beamshift-exact-length-payload-0123456789";
    let temp_file = RemoveFileOnDrop(std::env::temp_dir().join(format!(
        "beamshift_stream_test_{}.bin",
        unique_test_suffix()
    )));
    fs::write(temp_file.path(), payload)?;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let expected_len = payload.len().to_string();

    let server = thread::spawn(move || -> Result<(), io::Error> {
        let (mut stream, peer) = listener.accept()?;
        assert!(peer.ip().is_loopback());
        let req = read_http_request(&mut stream)?;
        assert!(
            req.head
                .starts_with("POST /api/vm-files/stream/req-stream-1 ")
        );
        assert_eq!(req.header_value("authorization"), Some("Bearer stream-tok"));
        assert_eq!(
            req.header_value("content-length"),
            Some(expected_len.as_str())
        );
        assert!(!req.has_header("transfer-encoding"));
        assert_eq!(req.header_value(HEADER_FILE_STATUS), Some("ok"));
        assert_eq!(
            req.header_value(HEADER_FILE_SIZE),
            Some(expected_len.as_str())
        );
        assert_eq!(req.body, payload);
        stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;
        Ok(())
    });

    let config = ClipboardConfig {
        base_url: format!("http://{addr}/api/clipboard"),
        token: String::from("stream-tok"),
    };
    let request = VmFileRequest {
        request_id: String::from("req-stream-1"),
        path: temp_file.path().to_string_lossy().into_owned(),
        max_bytes: None,
        if_none_match: None,
        mode: VmReadMode::Get { range: None },
    };
    stream_file_to_bridge(&config, &request)?;

    join_mock_server(server, "mock file stream server thread")?;
    Ok(())
}

#[test]
fn exact_length_reader_returns_unexpected_eof_when_source_is_shorter() -> Result<(), io::Error> {
    let mut source = Cursor::new(b"short".to_vec());
    let mut reader = ExactLengthReader {
        inner: &mut source,
        remaining: 10,
    };
    let mut buf = [0_u8; 16];
    let first = reader.read(&mut buf)?;
    assert_eq!(&buf[..first], b"short");

    let err = match reader.read(&mut buf) {
        Ok(n) => {
            return Err(io::Error::other(format!(
                "expected UnexpectedEof, read {n} bytes"
            )));
        }
        Err(err) => err,
    };
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

    let mut exact_source = Cursor::new(b"0123456789".to_vec());
    let mut exact_reader = ExactLengthReader {
        inner: &mut exact_source,
        remaining: 6,
    };
    let mut out = Vec::new();
    let total = exact_reader.read_to_end(&mut out)?;
    assert_eq!(total, 6);
    assert_eq!(out, b"012345");
    Ok(())
}

#[test]
fn receive_file_from_bridge_streams_chunked_and_rejects_unframed()
-> Result<(), Box<dyn std::error::Error>> {
    let upload_dir = RemoveDirOnDrop(
        std::env::temp_dir().join(format!("beamshift_upload_dir_{}", unique_test_suffix())),
    );
    let chunked_name = format!("chunked_{}.bin", unique_test_suffix());
    let chunked_path = upload_dir.path().join(&chunked_name);
    let expected_encoded_path = percent_encode(&chunked_path.to_string_lossy());

    let list_name = format!("list_chunked_{}.bin", unique_test_suffix());
    let list_path = upload_dir.path().join(&list_name);
    let expected_list_path = percent_encode(&list_path.to_string_lossy());

    let unframed_name = format!("unframed_{}.bin", unique_test_suffix());
    let unframed_path = upload_dir.path().join(&unframed_name);

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;

    let server = thread::spawn(move || -> Result<(), io::Error> {
        let (mut s1, peer1) = listener.accept()?;
        assert!(peer1.ip().is_loopback());
        let req1 = read_http_request(&mut s1)?;
        assert!(req1.head.starts_with("GET /api/vm-files/receive/up-1 "));
        assert_eq!(req1.header_value("authorization"), Some("Bearer recv-tok"));
        s1.write_all(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n6\r\nhello \r\n5\r\nworld\r\n0\r\n\r\n",
        )?;

        let (mut s2, peer2) = listener.accept()?;
        assert!(peer2.ip().is_loopback());
        let req2 = read_http_request(&mut s2)?;
        assert!(req2.head.starts_with("POST /api/vm-files/done/up-1 "));
        assert_eq!(req2.header_value(HEADER_FILE_STATUS), Some("ok"));
        assert_eq!(
            req2.header_value(HEADER_FILE_PATH),
            Some(expected_encoded_path.as_str())
        );
        s2.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;

        let (mut s3, peer3) = listener.accept()?;
        assert!(peer3.ip().is_loopback());
        let req3 = read_http_request(&mut s3)?;
        assert!(req3.head.starts_with("GET /api/vm-files/receive/up-list "));
        s3.write_all(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: identity, chunked\r\nConnection: close\r\n\r\n4\r\nlist\r\n0\r\n\r\n",
        )?;

        let (mut s4, peer4) = listener.accept()?;
        assert!(peer4.ip().is_loopback());
        let req4 = read_http_request(&mut s4)?;
        assert!(req4.head.starts_with("POST /api/vm-files/done/up-list "));
        assert_eq!(req4.header_value(HEADER_FILE_STATUS), Some("ok"));
        assert_eq!(
            req4.header_value(HEADER_FILE_PATH),
            Some(expected_list_path.as_str())
        );
        s4.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;

        let (mut s5, peer5) = listener.accept()?;
        assert!(peer5.ip().is_loopback());
        let req5 = read_http_request(&mut s5)?;
        assert!(req5.head.starts_with("GET /api/vm-files/receive/up-bad "));
        s5.write_all(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: notchunked\r\nConnection: close\r\n\r\nbody",
        )?;

        let (mut s6, peer6) = listener.accept()?;
        assert!(peer6.ip().is_loopback());
        let req6 = read_http_request(&mut s6)?;
        assert!(req6.head.starts_with("POST /api/vm-files/done/up-bad "));
        assert_eq!(req6.header_value(HEADER_FILE_STATUS), Some("error"));
        s6.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;
        Ok(())
    });

    let config = ClipboardConfig {
        base_url: format!("http://{addr}/api/clipboard"),
        token: String::from("recv-tok"),
    };
    let ok_req = VmFileWriteRequest {
        request_id: String::from("up-1"),
        filename: chunked_name.parse::<UploadFileName>()?,
    };
    receive_file_from_bridge_in(&config, &ok_req, upload_dir.path())?;
    assert_eq!(fs::read(&chunked_path)?, b"hello world");

    let list_req = VmFileWriteRequest {
        request_id: String::from("up-list"),
        filename: list_name.parse::<UploadFileName>()?,
    };
    receive_file_from_bridge_in(&config, &list_req, upload_dir.path())?;
    assert_eq!(fs::read(&list_path)?, b"list");

    let bad_req = VmFileWriteRequest {
        request_id: String::from("up-bad"),
        filename: unframed_name.parse::<UploadFileName>()?,
    };
    let bad_result = receive_file_from_bridge_in(&config, &bad_req, upload_dir.path());
    assert!(matches!(bad_result, Err(ShimError::Protocol { .. })));
    assert!(!unframed_path.exists());

    join_mock_server(server, "mock upload server thread")?;
    Ok(())
}

#[test]
fn post_mcp_json_sends_jsonrpc_and_handles_responses() -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let request_body = br#"{"jsonrpc":"2.0","id":1e2,"method":"tools/list"}"#;
    let notify_body = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;

    let server = thread::spawn(move || -> Result<(), io::Error> {
        let (mut s1, peer1) = listener.accept()?;
        assert!(peer1.ip().is_loopback());
        let req1 = read_http_request(&mut s1)?;
        assert!(req1.head.starts_with("POST /mcp "));
        assert_eq!(req1.header_value("authorization"), Some("Bearer mcp-tok"));
        assert_eq!(req1.header_value("content-type"), Some("application/json"));
        assert_eq!(req1.header_value("accept"), Some("application/json"));
        assert_eq!(req1.body, request_body);
        let reply = "{\n\"jsonrpc\":\"2.0\",\n\"id\":1e2,\n\"result\":{}\n}";
        let resp1 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        );
        s1.write_all(resp1.as_bytes())?;

        let (mut s2, peer2) = listener.accept()?;
        assert!(peer2.ip().is_loopback());
        let req2 = read_http_request(&mut s2)?;
        assert!(req2.head.starts_with("POST /mcp "));
        assert_eq!(req2.body, notify_body);
        s2.write_all(b"HTTP/1.1 202 Accepted\r\nConnection: close\r\n\r\n")?;
        Ok(())
    });

    let config = McpConfig {
        url: format!("http://{addr}/mcp"),
        token: String::from("mcp-tok"),
        events_url: None,
        notify_enabled: true,
    };
    let reply = post_mcp_json(&config, request_body, crate::IO_TIMEOUT)?;
    assert_eq!(
        reply.as_deref(),
        Some(r#"{ "jsonrpc":"2.0", "id":1e2, "result":{} }"#)
    );
    let notify_reply = post_mcp_json(&config, notify_body, crate::IO_TIMEOUT)?;
    assert_eq!(notify_reply, None);

    join_mock_server(server, "mock MCP server thread")?;
    Ok(())
}
