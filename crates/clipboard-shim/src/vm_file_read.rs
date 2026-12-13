// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;

use crate::http_range::{
    ConditionalRange, RangeResolution, ResolvedRange, etag_matches_if_none_match, format_etag,
};

use super::{
    ClipboardConfig, FILE_STREAM_CHUNK_BYTES, FILE_STREAM_TIMEOUT, ShimError, connect_bridge,
    connect_bridge_with_timeout, format_host_header, join_vm_files_path, percent_encode,
    read_error_detail, read_response_head,
};

#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "x86",
        target_arch = "arm",
        target_arch = "riscv64",
    )
))]
const OPEN_NONBLOCK_NOCTTY: i32 = 0o4000 | 0o400;

#[cfg(target_os = "macos")]
const OPEN_NONBLOCK_NOCTTY: i32 = 0x0004 | 0x2_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmReadMode {
    Head,
    Get { range: Option<ConditionalRange> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmFileRequest {
    pub request_id: String,
    pub path: String,
    pub max_bytes: Option<u64>,
    pub if_none_match: Option<String>,
    pub mode: VmReadMode,
}

enum FileStreamPlan {
    NotModified,
    Head,
    RangeNotSatisfiable,
    Partial(ResolvedRange),
    Full { length: u64 },
}

struct StreamMeta<'a> {
    total_size: u64,
    encoded_name: &'a str,
    etag: &'a str,
    mtime_secs: i64,
}

/// # Errors
pub fn stream_file_to_bridge(
    config: &ClipboardConfig,
    req: &VmFileRequest,
) -> Result<(), ShimError> {
    let path = PathBuf::from(&req.path);
    if !path.is_absolute() {
        return post_vm_file_status(config, &req.request_id, "forbidden");
    }

    let pre_meta = match fs::metadata(&path) {
        Ok(meta) => meta,
        Err(err) => {
            return post_vm_file_status(config, &req.request_id, io_error_status(&err));
        }
    };
    if !pre_meta.is_file() {
        return post_vm_file_status(config, &req.request_id, "not_file");
    }

    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_NONBLOCK_NOCTTY)
        .open(&path)
    {
        Ok(opened) => opened,
        Err(err) => {
            return post_vm_file_status(config, &req.request_id, io_error_status(&err));
        }
    };

    let Ok(meta) = file.metadata() else {
        return post_vm_file_status(config, &req.request_id, "error");
    };
    if !meta.is_file() {
        return post_vm_file_status(config, &req.request_id, "not_file");
    }
    let total_size = meta.len();
    if req.max_bytes.is_some_and(|limit| total_size > limit) {
        return post_vm_file_status(config, &req.request_id, "too_large");
    }

    let mtime_secs = meta.mtime();
    let etag = format_etag(total_size, mtime_secs, meta.mtime_nsec(), meta.ino());

    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("download");
    let encoded_name = percent_encode(filename);

    let plan = decide_stream_plan(req, total_size, &etag);
    if let FileStreamPlan::Partial(resolved) = plan {
        let Ok(landed) = file.seek(SeekFrom::Start(resolved.start)) else {
            return post_vm_file_status(config, &req.request_id, "error");
        };
        if landed != resolved.start {
            return post_vm_file_status(config, &req.request_id, "error");
        }
    }

    let stream_meta = StreamMeta {
        total_size,
        encoded_name: &encoded_name,
        etag: &etag,
        mtime_secs,
    };
    send_file_stream_response(config, &req.request_id, &stream_meta, &plan, &mut file)
}

fn io_error_status(err: &io::Error) -> &'static str {
    match err.kind() {
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::PermissionDenied => "forbidden",
        _ => "error",
    }
}

fn decide_stream_plan(req: &VmFileRequest, total_size: u64, etag: &str) -> FileStreamPlan {
    if req
        .if_none_match
        .as_deref()
        .is_some_and(|header| etag_matches_if_none_match(header, etag))
    {
        return FileStreamPlan::NotModified;
    }

    match &req.mode {
        VmReadMode::Head => FileStreamPlan::Head,
        VmReadMode::Get { range: None } => FileStreamPlan::Full { length: total_size },
        VmReadMode::Get {
            range: Some(conditional),
        } => {
            if conditional
                .if_range_etag
                .as_deref()
                .is_some_and(|expected| expected != etag)
            {
                return FileStreamPlan::Full { length: total_size };
            }
            match conditional.spec.resolve(total_size) {
                RangeResolution::Satisfiable(resolved) => FileStreamPlan::Partial(resolved),
                RangeResolution::NotSatisfiable { .. } => FileStreamPlan::RangeNotSatisfiable,
            }
        }
    }
}

fn send_file_stream_response(
    config: &ClipboardConfig,
    request_id: &str,
    meta: &StreamMeta<'_>,
    plan: &FileStreamPlan,
    file: &mut fs::File,
) -> Result<(), ShimError> {
    let encoded_id = percent_encode(request_id);
    let full_path = join_vm_files_path(&config.url.base_path, &format!("/stream/{encoded_id}"));
    let host_header = format_host_header(&config.url);

    let (status_tag, body_len, range_bounds) = match *plan {
        FileStreamPlan::NotModified => ("not_modified", 0, None),
        FileStreamPlan::Head => ("head", 0, None),
        FileStreamPlan::RangeNotSatisfiable => ("range_not_satisfiable", 0, None),
        FileStreamPlan::Partial(resolved) => (
            "partial",
            resolved.length,
            Some((resolved.start, resolved.end_inclusive)),
        ),
        FileStreamPlan::Full { length } => ("ok", length, None),
    };

    let mut header = format!(
        "POST {full_path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Authorization: Bearer {}\r\n\
         X-Beamshift-File-Status: {status_tag}\r\n\
         X-Beamshift-File-Size: {}\r\n\
         X-Beamshift-File-Name: {}\r\n\
         X-Beamshift-File-Etag: {}\r\n\
         X-Beamshift-File-Mtime-Secs: {}\r\n",
        config.token, meta.total_size, meta.encoded_name, meta.etag, meta.mtime_secs,
    );
    if let Some((start, end_inclusive)) = range_bounds {
        let write_result = write!(
            header,
            "X-Beamshift-File-Range-Start: {start}\r\n\
             X-Beamshift-File-Range-End: {end_inclusive}\r\n"
        );
        if write_result.is_err() {
            return Err(ShimError::Protocol {
                detail: String::from("failed to format range headers"),
            });
        }
    }
    if body_len > 0 {
        header.push_str("Content-Type: application/octet-stream\r\n");
    }
    if write!(
        header,
        "Content-Length: {body_len}\r\nConnection: close\r\n\r\n"
    )
    .is_err()
    {
        return Err(ShimError::Protocol {
            detail: String::from("failed to format stream headers"),
        });
    }

    let mut stream = connect_bridge_with_timeout(
        &config.url,
        Some(FILE_STREAM_TIMEOUT),
        Some(FILE_STREAM_TIMEOUT),
    )?;
    stream
        .write_all(header.as_bytes())
        .map_err(|source| ShimError::Io { source })?;

    if body_len > 0 {
        let mut buf = vec![0_u8; FILE_STREAM_CHUNK_BYTES];
        let mut remaining = body_len;
        while remaining > 0 {
            let want = usize::try_from(remaining)
                .unwrap_or(FILE_STREAM_CHUNK_BYTES)
                .min(buf.len());
            let read = file
                .read(&mut buf[..want])
                .map_err(|source| ShimError::Io { source })?;
            if read == 0 {
                return Err(ShimError::Protocol {
                    detail: String::from("file truncated while streaming"),
                });
            }
            stream
                .write_all(&buf[..read])
                .map_err(|source| ShimError::Io { source })?;
            remaining = remaining.saturating_sub(u64::try_from(read).unwrap_or(u64::MAX));
        }
    }
    stream.flush().map_err(|source| ShimError::Io { source })?;

    let mut resp_reader = BufReader::new(stream);
    let head = read_response_head(&mut resp_reader)?;
    if head.status >= 400 {
        let detail = read_error_detail(&mut resp_reader, &head);
        return Err(ShimError::Server {
            status: head.status,
            detail,
        });
    }
    Ok(())
}

fn post_vm_file_status(
    config: &ClipboardConfig,
    request_id: &str,
    status_code: &str,
) -> Result<(), ShimError> {
    let encoded_id = percent_encode(request_id);
    let full_path = join_vm_files_path(&config.url.base_path, &format!("/stream/{encoded_id}"));
    let host_header = format_host_header(&config.url);
    let mut stream = connect_bridge(&config.url)?;
    let req = format!(
        "POST {full_path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Authorization: Bearer {}\r\n\
         X-Beamshift-File-Status: {status_code}\r\n\
         Content-Length: 0\r\n\
         Connection: close\r\n\r\n",
        config.token
    );
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|source| ShimError::Io { source })?;

    let mut resp_reader = BufReader::new(stream);
    let head = read_response_head(&mut resp_reader)?;
    if head.status >= 400 {
        let detail = read_error_detail(&mut resp_reader, &head);
        return Err(ShimError::Server {
            status: head.status,
            detail,
        });
    }
    Ok(())
}
