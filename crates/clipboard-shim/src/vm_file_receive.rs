// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use beamshift_guest_wire::{
    HEADER_FILE_PATH, HEADER_FILE_STATUS, VM_FILES_DONE_SUBPATH, VM_FILES_RECEIVE_SUBPATH,
    VmFileWriteStatus,
};
use ureq::Body;
use ureq::http::Response;

use super::{
    ClipboardConfig, FILE_STREAM_TIMEOUT, RequestTimeouts, STREAM_CHUNK_BYTES, ShimError,
    bearer_header, build_agent, check_response_status, join_vm_files_url, percent_encode,
    write_stderr_line,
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
    const fn status(&self) -> VmFileWriteStatus {
        match self {
            Self::Saved { .. } => VmFileWriteStatus::Ok,
            Self::OutOfSpace => VmFileWriteStatus::NoSpace,
            Self::Failed => VmFileWriteStatus::Error,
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

pub fn receive_file_from_bridge(
    config: &ClipboardConfig,
    req: &VmFileWriteRequest,
) -> Result<(), ShimError> {
    receive_file_from_bridge_in(config, req, Path::new(UPLOAD_DIR))
}

pub(crate) fn receive_file_from_bridge_in(
    config: &ClipboardConfig,
    req: &VmFileWriteRequest,
    upload_dir: &Path,
) -> Result<(), ShimError> {
    let saved_path = match save_upload(config, req, upload_dir) {
        Ok(path) => path,
        Err(err) => {
            if let Err(report_err) =
                post_write_report(config, &req.request_id, &WriteReport::for_error(&err))
            {
                write_stderr_line(format_args!(
                    "beamshift-vm-filesd: failed to report upload failure: {report_err}"
                ));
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

fn save_upload(
    config: &ClipboardConfig,
    req: &VmFileWriteRequest,
    upload_dir: &Path,
) -> Result<PathBuf, ShimError> {
    prepare_private_upload_dir(upload_dir)?;
    let final_path = upload_dir.join(req.filename.as_str());
    let PartialUpload { mut file, guard } =
        PartialUpload::create(upload_dir.join(partial_upload_name(&req.filename)))?;

    let mut response = open_upload_stream(config, &req.request_id)?;
    let mut reader = response.body_mut().as_reader();
    let mut buf = vec![0_u8; STREAM_CHUNK_BYTES];
    loop {
        let read = reader
            .read(&mut buf)
            .map_err(|source| ShimError::Io { source })?;
        if read == 0 {
            break;
        }
        file.write_all(&buf[..read])
            .map_err(|source| ShimError::SaveUpload {
                path: guard.path.clone(),
                source,
            })?;
    }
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
) -> Result<Response<Body>, ShimError> {
    let url = join_vm_files_url(
        &config.base_url,
        &format!("{VM_FILES_RECEIVE_SUBPATH}/{}", percent_encode(request_id)),
    );
    let agent = build_agent(RequestTimeouts::stream(FILE_STREAM_TIMEOUT));
    let mut response = agent
        .get(&url)
        .header("Authorization", &bearer_header(&config.token))
        .call()
        .map_err(|source| ShimError::Http {
            source: Box::new(source),
        })?;

    check_response_status(&mut response)?;

    let has_chunked = response
        .headers()
        .get_all("transfer-encoding")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|raw| raw.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case("chunked"));
    if !has_chunked && response.body().content_length().is_none() {
        return Err(ShimError::Protocol {
            detail: String::from("upload stream was not framed"),
        });
    }
    Ok(response)
}

fn post_write_report(
    config: &ClipboardConfig,
    request_id: &str,
    report: &WriteReport<'_>,
) -> Result<(), ShimError> {
    let url = join_vm_files_url(
        &config.base_url,
        &format!("{VM_FILES_DONE_SUBPATH}/{}", percent_encode(request_id)),
    );
    let agent = build_agent(RequestTimeouts::standard());
    let mut request = agent
        .post(&url)
        .header("Authorization", &bearer_header(&config.token))
        .header(HEADER_FILE_STATUS, report.status().as_str());
    if let WriteReport::Saved { path } = report {
        request = request.header(HEADER_FILE_PATH, &percent_encode(path));
    }
    let mut response = request.send_empty().map_err(|source| ShimError::Http {
        source: Box::new(source),
    })?;

    check_response_status(&mut response)
}

fn remove_unclaimed_upload(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        write_stderr_line(format_args!(
            "beamshift-vm-filesd: failed to remove unclaimed upload {}: {err}",
            path.display()
        ));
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
