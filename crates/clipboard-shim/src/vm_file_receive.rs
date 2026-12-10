// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, BufReader, Write};
use std::net::TcpStream;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use super::{
    ClipboardConfig, FILE_STREAM_TIMEOUT, IO_TIMEOUT, ShimError, TrackingWriter, connect_bridge,
    connect_bridge_with_timeout, decode_chunked_stream, format_host_header, join_vm_files_path,
    percent_encode, read_error_detail, read_response_head,
};

const UPLOAD_DIR: &str = "/tmp/beamshift-uploads";
const OWN_PROCESS_DIR: &str = "/proc/self";
const PRIVATE_DIR_MODE: u32 = 0o700;
const PRIVATE_FILE_MODE: u32 = 0o600;
const PARTIAL_SUFFIX: &str = ".part";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadFileName(String);

impl UploadFileName {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for UploadFileName {
    type Err = ShimError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let shell_safe = raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
        if shell_safe && !raw.is_empty() && !raw.starts_with('.') {
            Ok(Self(raw.to_owned()))
        } else {
            Err(ShimError::Protocol {
                detail: format!("poll response has unsafe upload file name {raw:?}"),
            })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmFileWriteRequest {
    pub request_id: String,
    pub filename: UploadFileName,
}

enum WriteReport<'path> {
    Saved { path: &'path str },
    OutOfSpace,
    Failed,
}

impl WriteReport<'_> {
    const fn status_header_value(&self) -> &'static str {
        match self {
            Self::Saved { .. } => "ok",
            Self::OutOfSpace => "no_space",
            Self::Failed => "error",
        }
    }

    fn for_error(err: &ShimError) -> Self {
        let io_error = match err {
            ShimError::Io { source } | ShimError::SaveUpload { source, .. } => Some(source),
            _ => None,
        };
        if io_error.is_some_and(|source| {
            matches!(
                source.kind(),
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
            )
        }) {
            Self::OutOfSpace
        } else {
            Self::Failed
        }
    }
}

/// Streams an upload offered by the Beamshift server into the private upload directory and
/// reports the saved path, or the failure, back to the server.
///
/// # Errors
/// Returns [`ShimError`] when the file could not be saved or the server rejected the report.
pub fn receive_file_from_bridge(
    config: &ClipboardConfig,
    req: &VmFileWriteRequest,
) -> Result<(), ShimError> {
    let saved_path = match save_upload(config, req) {
        Ok(path) => path,
        Err(err) => {
            if let Err(report_err) =
                post_write_report(config, &req.request_id, &WriteReport::for_error(&err))
            {
                eprintln!("beamshift-vm-filesd: failed to report upload failure: {report_err}");
            }
            return Err(err);
        }
    };
    let reported = saved_path
        .to_str()
        .ok_or_else(|| ShimError::Protocol {
            detail: String::from("saved upload path is not valid UTF-8"),
        })
        .and_then(|path| post_write_report(config, &req.request_id, &WriteReport::Saved { path }));
    if reported.is_err() {
        remove_unclaimed_upload(&saved_path);
    }
    reported
}

fn save_upload(config: &ClipboardConfig, req: &VmFileWriteRequest) -> Result<PathBuf, ShimError> {
    let upload_dir = Path::new(UPLOAD_DIR);
    prepare_private_upload_dir(upload_dir)?;
    let final_path = upload_dir.join(req.filename.as_str());
    let PartialUpload { mut file, guard } =
        PartialUpload::create(upload_dir.join(partial_upload_name(&req.filename)))?;

    let mut reader = open_upload_stream(config, &req.request_id)?;
    let mut tracker = TrackingWriter {
        inner: &mut file,
        bytes_written: 0,
        last_byte: None,
        max_bytes: None,
    };
    decode_chunked_stream(&mut reader, &mut tracker)?;
    file.sync_all().map_err(|source| ShimError::SaveUpload {
        path: guard.path.clone(),
        source,
    })?;
    drop(file);
    guard.move_into_place(&final_path)?;
    Ok(final_path)
}

fn prepare_private_upload_dir(dir: &Path) -> Result<(), ShimError> {
    match DirBuilder::new().mode(PRIVATE_DIR_MODE).create(dir) {
        Ok(()) => {}
        Err(source) if source.kind() == io::ErrorKind::AlreadyExists => {
            ensure_own_real_directory(dir)?;
        }
        Err(source) => return Err(upload_dir_error(dir, source)),
    }
    fs::set_permissions(dir, Permissions::from_mode(PRIVATE_DIR_MODE))
        .map_err(|source| upload_dir_error(dir, source))
}

fn ensure_own_real_directory(dir: &Path) -> Result<(), ShimError> {
    let existing = fs::symlink_metadata(dir).map_err(|source| upload_dir_error(dir, source))?;
    let own_uid = fs::metadata(OWN_PROCESS_DIR)
        .map_err(|source| upload_dir_error(dir, source))?
        .uid();
    if existing.is_dir() && existing.uid() == own_uid {
        Ok(())
    } else {
        Err(ShimError::UploadDirectoryNotPrivate {
            path: dir.to_path_buf(),
        })
    }
}

fn upload_dir_error(dir: &Path, source: io::Error) -> ShimError {
    ShimError::UploadDirectory {
        path: dir.to_path_buf(),
        source,
    }
}

/// Removes the hidden partial files that an earlier run left behind when it stopped mid-upload.
///
/// # Errors
/// Returns [`ShimError`] when the upload directory is not a private directory owned by this user or
/// cannot be listed.
pub fn remove_leftover_partial_uploads() -> Result<(), ShimError> {
    let dir = Path::new(UPLOAD_DIR);
    match fs::symlink_metadata(dir) {
        Ok(_) => ensure_own_real_directory(dir)?,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(upload_dir_error(dir, source)),
    }
    for entry in fs::read_dir(dir).map_err(|source| upload_dir_error(dir, source))? {
        let entry = entry.map_err(|source| upload_dir_error(dir, source))?;
        let is_file = entry
            .file_type()
            .map_err(|source| upload_dir_error(dir, source))?
            .is_file();
        if is_file && is_partial_upload_name(&entry.file_name()) {
            remove_unclaimed_upload(&entry.path());
        }
    }
    Ok(())
}

fn partial_upload_name(filename: &UploadFileName) -> String {
    format!(".{}{PARTIAL_SUFFIX}", filename.as_str())
}

fn is_partial_upload_name(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix('.'))
        .and_then(|name| name.strip_suffix(PARTIAL_SUFFIX))
        .is_some_and(|filename| filename.parse::<UploadFileName>().is_ok())
}

fn open_upload_stream(
    config: &ClipboardConfig,
    request_id: &str,
) -> Result<BufReader<TcpStream>, ShimError> {
    let full_path = join_vm_files_path(
        &config.url.base_path,
        &format!("/receive/{}", percent_encode(request_id)),
    );
    let host_header = format_host_header(&config.url);
    let mut stream =
        connect_bridge_with_timeout(&config.url, Some(FILE_STREAM_TIMEOUT), Some(IO_TIMEOUT))?;
    let req = format!(
        "GET {full_path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Authorization: Bearer {}\r\n\
         Connection: close\r\n\r\n",
        config.token
    );
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|source| ShimError::Io { source })?;

    let mut reader = BufReader::new(stream);
    let head = read_response_head(&mut reader)?;
    if head.status >= 400 {
        let detail = read_error_detail(&mut reader, &head);
        return Err(ShimError::Server {
            status: head.status,
            detail,
        });
    }
    if !head.chunked {
        return Err(ShimError::Protocol {
            detail: String::from("upload stream was not chunked"),
        });
    }
    Ok(reader)
}

fn post_write_report(
    config: &ClipboardConfig,
    request_id: &str,
    report: &WriteReport<'_>,
) -> Result<(), ShimError> {
    let full_path = join_vm_files_path(
        &config.url.base_path,
        &format!("/done/{}", percent_encode(request_id)),
    );
    let host_header = format_host_header(&config.url);
    let path_header = match report {
        WriteReport::Saved { path } => {
            format!("X-Beamshift-File-Path: {}\r\n", percent_encode(path))
        }
        WriteReport::OutOfSpace | WriteReport::Failed => String::new(),
    };
    let mut stream = connect_bridge(&config.url)?;
    let req = format!(
        "POST {full_path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Authorization: Bearer {}\r\n\
         X-Beamshift-File-Status: {}\r\n\
         {path_header}\
         Content-Length: 0\r\n\
         Connection: close\r\n\r\n",
        config.token,
        report.status_header_value(),
    );
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|source| ShimError::Io { source })?;

    let mut reader = BufReader::new(stream);
    let head = read_response_head(&mut reader)?;
    if head.status >= 400 {
        let detail = read_error_detail(&mut reader, &head);
        return Err(ShimError::Server {
            status: head.status,
            detail,
        });
    }
    Ok(())
}

fn remove_unclaimed_upload(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        eprintln!(
            "beamshift-vm-filesd: failed to remove unclaimed upload {}: {err}",
            path.display()
        );
    }
}

struct PartialUpload {
    file: File,
    guard: PartialFileGuard,
}

impl PartialUpload {
    fn create(path: PathBuf) -> Result<Self, ShimError> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_FILE_MODE)
            .open(&path)
            .map_err(|source| ShimError::SaveUpload {
                path: path.clone(),
                source,
            })?;
        Ok(Self {
            file,
            guard: PartialFileGuard { path, moved: false },
        })
    }
}

struct PartialFileGuard {
    path: PathBuf,
    moved: bool,
}

impl PartialFileGuard {
    fn move_into_place(mut self, final_path: &Path) -> Result<(), ShimError> {
        fs::rename(&self.path, final_path).map_err(|source| ShimError::SaveUpload {
            path: final_path.to_path_buf(),
            source,
        })?;
        self.moved = true;
        Ok(())
    }
}

impl Drop for PartialFileGuard {
    fn drop(&mut self) {
        if !self.moved {
            remove_unclaimed_upload(&self.path);
        }
    }
}
