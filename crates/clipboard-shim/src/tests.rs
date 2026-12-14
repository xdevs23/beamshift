// SPDX-License-Identifier: AGPL-3.0-only

use std::io::{self, Cursor, Read, Write};
use std::net::TcpListener;
use std::thread;

use beamshift_guest_wire::VmFilePollCommand;
use beamshift_http_range::{ByteRangeSpec, ConditionalRange};
use serde_json::{Value, json};

use crate::mcp_client::{IncomingId, classify_incoming_id, write_jsonrpc_error};
use crate::vm_telemetry::parse_vm_resources_json;
use crate::{
    ClipboardConfig, ShimError, TrimTrailingNewlineReader, VmFileCommand, VmReadMode, join_url,
    join_vm_files_url, parse_vm_file_command, poll_vm_file_command, stream_get, stream_post,
    validate_bridge_credentials,
};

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
fn validate_bridge_credentials_accepts_http_and_rejects_invalid() -> Result<(), ShimError> {
    let (url, token) =
        validate_bridge_credentials("http://host.internal:4242/api/clipboard/", "tok-123")?;
    assert_eq!(url, "http://host.internal:4242/api/clipboard");
    assert_eq!(token, "tok-123");

    let (ipv6_url, _) = validate_bridge_credentials("http://[::1]:8080/api/mcp", "tok")?;
    assert_eq!(ipv6_url, "http://[::1]:8080/api/mcp");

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

    let malformed = parse_vm_resources_json("{not json");
    assert_eq!(malformed.mem_launched, None);
    assert_eq!(malformed.store_used, None);
}

#[test]
fn mcp_classify_id_and_write_error_use_typed_json() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        classify_incoming_id(r#"{"jsonrpc":"2.0","id":"abc","method":"ping"}"#),
        IncomingId::Scalar(json!("abc"))
    );
    assert_eq!(
        classify_incoming_id(r#"{"jsonrpc":"2.0","id":42,"method":"ping"}"#),
        IncomingId::Scalar(json!(42))
    );
    assert_eq!(
        classify_incoming_id(r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#),
        IncomingId::Scalar(Value::Null)
    );
    assert_eq!(
        classify_incoming_id(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
        IncomingId::Notification
    );
    assert_eq!(
        classify_incoming_id(r#"{"jsonrpc":"2.0","id":{"nested":1},"method":"ping"}"#),
        IncomingId::Malformed
    );
    assert_eq!(classify_incoming_id("not json"), IncomingId::Malformed);

    let mut buf = Vec::new();
    write_jsonrpc_error(&mut buf, json!(7), -32000, "line1\n\"quoted\"")?;
    let line = std::str::from_utf8(&buf)?;
    assert!(line.ends_with('\n'));
    let parsed: Value = serde_json::from_str(line.trim_end())?;
    assert_eq!(parsed["jsonrpc"], "2.0");
    assert_eq!(parsed["id"], 7);
    assert_eq!(parsed["error"]["code"], -32000);
    assert_eq!(parsed["error"]["message"], "line1\n\"quoted\"");
    Ok(())
}

#[test]
fn ureq_client_streams_clipboard_and_polls_vm_commands() -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;

    let server = thread::spawn(move || -> Result<(), io::Error> {
        let (mut s1, _) = listener.accept()?;
        let mut req_buf = [0_u8; 2048];
        let n1 = s1.read(&mut req_buf)?;
        assert!(n1 > 0);
        s1.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
        )?;

        let (mut s2, _) = listener.accept()?;
        let mut received = Vec::new();
        let mut chunk = [0_u8; 1024];
        while !received.windows(5).any(|w| w == b"0\r\n\r\n") {
            let n2 = s2.read(&mut chunk)?;
            if n2 == 0 {
                break;
            }
            received.extend_from_slice(&chunk[..n2]);
        }
        let raw_req = String::from_utf8_lossy(&received);
        assert!(raw_req.contains("POST /api/clipboard/copy"));
        assert!(raw_req.contains("\r\n5\r\nhello\r\n0\r\n\r\n"));
        s2.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;

        let (mut s3, _) = listener.accept()?;
        let mut req_buf3 = [0_u8; 2048];
        let n3 = s3.read(&mut req_buf3)?;
        assert!(n3 > 0);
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

    match server.join() {
        Ok(res) => res?,
        Err(_) => {
            return Err(io::Error::other("mock HTTP server thread panicked").into());
        }
    }
    Ok(())
}
