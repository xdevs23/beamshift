// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use beamshift_confined_fs::{OpenRegularFileError, open_regular_file};
use beamshift_guest_wire::{
    HEADER_FILE_ETAG, HEADER_FILE_MTIME_SECS, HEADER_FILE_NAME, HEADER_FILE_RANGE_END,
    HEADER_FILE_RANGE_START, HEADER_FILE_SIZE, HEADER_FILE_STATUS, VM_FILES_STREAM_SUBPATH,
    VmFileStreamStatus,
};
use beamshift_http_range::{
    ConditionalRange, RangeResolution, ResolvedRange, etag_matches_if_none_match, format_etag,
};
use ureq::SendBody;

use super::{
    ClipboardConfig, FILE_STREAM_TIMEOUT, RequestTimeouts, ShimError, bearer_header, build_agent,
    check_response_status, join_vm_files_url, percent_encode,
};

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

pub fn stream_file_to_bridge(
    config: &ClipboardConfig,
    req: &VmFileRequest,
) -> Result<(), ShimError> {
    let path = PathBuf::from(&req.path);
    if !path.is_absolute() {
        return post_vm_file_status(config, &req.request_id, VmFileStreamStatus::Forbidden);
    }

    let (mut file, meta) = match open_regular_file(&path, false) {
        Ok(opened) => opened,
        Err(err) => {
            let status = match err {
                OpenRegularFileError::NotFound => VmFileStreamStatus::NotFound,
                OpenRegularFileError::NotRegular => VmFileStreamStatus::NotFile,
                OpenRegularFileError::PermissionDenied(_) => VmFileStreamStatus::Forbidden,
                OpenRegularFileError::Io(_) => VmFileStreamStatus::Error,
            };
            return post_vm_file_status(config, &req.request_id, status);
        }
    };
    let total_size = meta.len();
    if req.max_bytes.is_some_and(|limit| total_size > limit) {
        return post_vm_file_status(config, &req.request_id, VmFileStreamStatus::TooLarge);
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
            return post_vm_file_status(config, &req.request_id, VmFileStreamStatus::Error);
        };
        if landed != resolved.start {
            return post_vm_file_status(config, &req.request_id, VmFileStreamStatus::Error);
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
    let url = join_vm_files_url(
        &config.base_url,
        &format!("{VM_FILES_STREAM_SUBPATH}/{encoded_id}"),
    );

    let (status_tag, body_len, range_bounds) = match *plan {
        FileStreamPlan::NotModified => (VmFileStreamStatus::NotModified, 0, None),
        FileStreamPlan::Head => (VmFileStreamStatus::Head, 0, None),
        FileStreamPlan::RangeNotSatisfiable => (VmFileStreamStatus::RangeNotSatisfiable, 0, None),
        FileStreamPlan::Partial(resolved) => (
            VmFileStreamStatus::Partial,
            resolved.length,
            Some((resolved.start, resolved.end_inclusive)),
        ),
        FileStreamPlan::Full { length } => (VmFileStreamStatus::Ok, length, None),
    };

    let agent = build_agent(RequestTimeouts::stream(FILE_STREAM_TIMEOUT));
    let mut request = agent
        .post(&url)
        .header("Authorization", &bearer_header(&config.token))
        .header(HEADER_FILE_STATUS, status_tag.as_str())
        .header(HEADER_FILE_SIZE, &meta.total_size.to_string())
        .header(HEADER_FILE_NAME, meta.encoded_name)
        .header(HEADER_FILE_ETAG, meta.etag)
        .header(HEADER_FILE_MTIME_SECS, &meta.mtime_secs.to_string());

    if let Some((start, end_inclusive)) = range_bounds {
        request = request
            .header(HEADER_FILE_RANGE_START, &start.to_string())
            .header(HEADER_FILE_RANGE_END, &end_inclusive.to_string());
    }

    let mut response = if body_len > 0 {
        let mut exact = ExactLengthReader {
            inner: file,
            remaining: body_len,
        };
        request
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", &body_len.to_string())
            .send(SendBody::from_reader(&mut exact))
    } else {
        request.send_empty()
    }
    .map_err(|source| ShimError::Http {
        source: Box::new(source),
    })?;

    check_response_status(&mut response)
}

fn post_vm_file_status(
    config: &ClipboardConfig,
    request_id: &str,
    status: VmFileStreamStatus,
) -> Result<(), ShimError> {
    let encoded_id = percent_encode(request_id);
    let url = join_vm_files_url(
        &config.base_url,
        &format!("{VM_FILES_STREAM_SUBPATH}/{encoded_id}"),
    );
    let agent = build_agent(RequestTimeouts::standard());
    let mut response = agent
        .post(&url)
        .header("Authorization", &bearer_header(&config.token))
        .header(HEADER_FILE_STATUS, status.as_str())
        .send_empty()
        .map_err(|source| ShimError::Http {
            source: Box::new(source),
        })?;

    check_response_status(&mut response)
}

pub(crate) struct ExactLengthReader<'a, R: Read> {
    pub(crate) inner: &'a mut R,
    pub(crate) remaining: u64,
}

impl<R: Read> Read for ExactLengthReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Ok(0);
        }
        let limit = usize::try_from(self.remaining)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let read = self.inner.read(&mut buf[..limit])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "file truncated while streaming",
            ));
        }
        self.remaining = self
            .remaining
            .saturating_sub(u64::try_from(read).unwrap_or(u64::MAX));
        Ok(read)
    }
}
