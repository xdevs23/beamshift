// SPDX-License-Identifier: AGPL-3.0-only

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bzip2::read::MultiBzDecoder;
use sha2::{Digest, Sha256};
use tar::EntryType;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport, time,
};

use crate::error::{ModelStoreError, UnsafeEntryReason};

const DOWNLOAD_FILE_NAME: &str = ".nemotron-download.part";
const EXTRACT_DIR_NAME: &str = ".nemotron-extract";
const CHECKSUMS_FILE_NAME: &str = "checksums.txt";
// Product choices: stream the download in 64 KiB reads and report progress roughly every 120 ms or
// every 512 KiB, whichever comes first.
const DOWNLOAD_BUFFER_BYTES: usize = 64 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(120);
const PROGRESS_STEP_BYTES: u64 = 512 * 1024;
// Product choice: a download whose connection stays silent for 30 s fails, so a stalled peer can
// neither wedge voice nor delay server shutdown past the next check of the shutdown token.
const NETWORK_STALL_LIMIT: Duration = Duration::from_secs(30);

pub(crate) struct ModelSpec {
    dir_name: &'static str,
    archive_url: &'static str,
    archive_bytes: u64,
    archive_sha256: &'static str,
    pub(crate) sample_rate_hz: i32,
    pub(crate) feature_dim: i32,
    pub(crate) feature_window: Duration,
}

// Release asset published by the sherpa-onnx project:
// https://github.com/k2-fsa/sherpa-onnx/releases/tag/asr-models
// The model decodes 1120 ms chunks, each over a 1210 ms feature window (chunk_shift=112 and
// window_size=121 frames of 10 ms in the model metadata).
pub(crate) const NEMOTRON_STREAMING: ModelSpec = ModelSpec {
    dir_name: "nemotron-3.5-asr-streaming-0.6b-1120ms-int8",
    archive_url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-nemotron-3.5-asr-streaming-0.6b-1120ms-int8-2026-06-11.tar.bz2",
    archive_bytes: 475_276_334,
    archive_sha256: "adbdd5e9fef87300c37cebfcfc4f1ebe56845c860c8a760af0a1dd65ce9beed3",
    sample_rate_hz: 16_000,
    feature_dim: 128,
    feature_window: Duration::from_millis(1210),
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelFile {
    Encoder,
    Decoder,
    Joiner,
    Tokens,
}

impl ModelFile {
    const ALL: [Self; 4] = [Self::Encoder, Self::Decoder, Self::Joiner, Self::Tokens];

    fn file_name(self) -> &'static str {
        match self {
            Self::Encoder => "encoder.int8.onnx",
            Self::Decoder => "decoder.int8.onnx",
            Self::Joiner => "joiner.int8.onnx",
            Self::Tokens => "tokens.txt",
        }
    }

    fn from_file_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|file| file.file_name() == name)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct InstalledModel {
    dir: PathBuf,
}

impl InstalledModel {
    pub(crate) fn path(&self, file: ModelFile) -> PathBuf {
        self.dir.join(file.file_name())
    }
}

/// Outcome of comparing the installed model files with the checksums recorded at extraction.
#[derive(Debug)]
pub(crate) enum ModelIntegrity {
    Intact,
    Corrupt(ModelStoreError),
}

#[derive(Debug, Clone)]
pub(crate) enum DownloadState {
    InProgress { bytes_done: u64, bytes_total: u64 },
    Finished(Result<InstalledModel, Arc<ModelStoreError>>),
}

struct ActiveDownload {
    state: watch::Receiver<DownloadState>,
    task: JoinHandle<()>,
}

#[derive(Debug, Clone)]
struct ModelPaths {
    models_dir: PathBuf,
    install_dir: PathBuf,
    archive: PathBuf,
    extract_dir: PathBuf,
}

pub(crate) struct ModelStore {
    spec: &'static ModelSpec,
    paths: ModelPaths,
    active_download: Mutex<Option<ActiveDownload>>,
    install_changes: watch::Sender<()>,
}

impl ModelStore {
    pub(crate) fn new(data_dir: &Path, spec: &'static ModelSpec) -> Self {
        let models_dir = data_dir.join("models");
        Self {
            spec,
            paths: ModelPaths {
                install_dir: models_dir.join(spec.dir_name),
                archive: models_dir.join(DOWNLOAD_FILE_NAME),
                extract_dir: models_dir.join(EXTRACT_DIR_NAME),
                models_dir,
            },
            active_download: Mutex::new(None),
            install_changes: watch::Sender::new(()),
        }
    }

    pub(crate) fn subscribe_install_changes(&self) -> watch::Receiver<()> {
        self.install_changes.subscribe()
    }

    pub(crate) fn spec(&self) -> &'static ModelSpec {
        self.spec
    }

    pub(crate) fn installed(&self) -> Option<InstalledModel> {
        verify_model_dir(&self.paths.install_dir).ok()
    }

    /// Joins the download already running, or starts one, so concurrent callers share one transfer.
    pub(crate) fn subscribe_download(
        &self,
        server_shutdown: &CancellationToken,
    ) -> watch::Receiver<DownloadState> {
        let mut active = lock_download(&self.active_download);
        if let Some(download) = active.as_ref().filter(|download| {
            !download.task.is_finished()
                || matches!(*download.state.borrow(), DownloadState::Finished(Ok(_)))
        }) {
            return download.state.clone();
        }

        let (progress, state) = watch::channel(DownloadState::InProgress {
            bytes_done: 0,
            bytes_total: self.spec.archive_bytes,
        });
        let job = DownloadJob {
            spec: self.spec,
            paths: self.paths.clone(),
            shutdown: server_shutdown.clone(),
        };
        let install_changes = self.install_changes.clone();
        let task = tokio::task::spawn_blocking(move || {
            let outcome = job.run(&progress).map_err(Arc::new);
            if outcome.is_ok() {
                install_changes.send_replace(());
            }
            progress.send_modify(|current| *current = DownloadState::Finished(outcome));
        });
        *active = Some(ActiveDownload {
            state: state.clone(),
            task,
        });
        state
    }

    /// Hashes the installed files and compares them with the recorded checksums. Returns an error
    /// only when a file could not be read, which leaves the integrity unknown.
    pub(crate) fn check_integrity(&self) -> Result<ModelIntegrity, ModelStoreError> {
        let dir = &self.paths.install_dir;
        let manifest_path = dir.join(CHECKSUMS_FILE_NAME);
        let manifest = match fs::read_to_string(&manifest_path) {
            Ok(manifest) => manifest,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Ok(ModelIntegrity::Corrupt(ModelStoreError::MissingChecksums {
                    path: manifest_path,
                }));
            }
            Err(source) => {
                return Err(ModelStoreError::ReadChecksums {
                    path: manifest_path,
                    source,
                });
            }
        };
        match check_model_files(dir) {
            Ok(()) => {}
            Err(error @ ModelStoreError::InspectModelFile { .. }) => return Err(error),
            Err(problem) => return Ok(ModelIntegrity::Corrupt(problem)),
        }
        for file in ModelFile::ALL {
            let Some(expected) = recorded_digest(&manifest, file) else {
                return Ok(ModelIntegrity::Corrupt(
                    ModelStoreError::MalformedChecksums {
                        path: manifest_path,
                    },
                ));
            };
            let path = dir.join(file.file_name());
            let actual = hash_file(&path).map_err(|source| ModelStoreError::ReadModelFile {
                path: path.clone(),
                source,
            })?;
            if actual != expected {
                return Ok(ModelIntegrity::Corrupt(ModelStoreError::ChecksumMismatch {
                    path,
                }));
            }
        }
        Ok(ModelIntegrity::Intact)
    }

    pub(crate) fn invalidate_model_dir(&self) -> Result<(), ModelStoreError> {
        let mut active = lock_download(&self.active_download);
        if active
            .as_ref()
            .is_some_and(|download| download.task.is_finished())
        {
            *active = None;
        }
        remove_dir_if_present(&self.paths.install_dir).map_err(|source| {
            ModelStoreError::RemoveModelDir {
                path: self.paths.install_dir.clone(),
                source,
            }
        })?;
        self.install_changes.send_replace(());
        Ok(())
    }
}

fn lock_download(
    slot: &Mutex<Option<ActiveDownload>>,
) -> std::sync::MutexGuard<'_, Option<ActiveDownload>> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

struct DownloadJob {
    spec: &'static ModelSpec,
    paths: ModelPaths,
    shutdown: CancellationToken,
}

impl DownloadJob {
    fn run(
        &self,
        progress: &watch::Sender<DownloadState>,
    ) -> Result<InstalledModel, ModelStoreError> {
        fs::create_dir_all(&self.paths.models_dir).map_err(|source| {
            ModelStoreError::CreateModelsDir {
                path: self.paths.models_dir.clone(),
                source,
            }
        })?;
        self.remove_leftovers()?;
        info!(url = self.spec.archive_url, "downloading speech model");
        let installed = self
            .download_archive(progress)
            .and_then(|()| self.extract_model())
            .and_then(|()| self.install());
        if let Err(error) = self.remove_leftovers() {
            warn!(%error, "failed to clean up speech model download files");
        }
        if installed.is_ok() {
            info!(dir = %self.paths.install_dir.display(), "speech model installed");
        }
        installed
    }

    fn remove_leftovers(&self) -> Result<(), ModelStoreError> {
        remove_file_if_present(&self.paths.archive).map_err(|source| {
            ModelStoreError::RemoveStalePath {
                path: self.paths.archive.clone(),
                source,
            }
        })?;
        remove_dir_if_present(&self.paths.extract_dir).map_err(|source| {
            ModelStoreError::RemoveStalePath {
                path: self.paths.extract_dir.clone(),
                source,
            }
        })
    }

    fn download_archive(
        &self,
        progress: &watch::Sender<DownloadState>,
    ) -> Result<(), ModelStoreError> {
        let response = build_agent()
            .get(self.spec.archive_url)
            .call()
            .map_err(|error| ModelStoreError::Request(Box::new(error)))?;
        let mut body = response.into_body().into_reader();
        let write_error = |source| ModelStoreError::WriteArchive {
            path: self.paths.archive.clone(),
            source,
        };
        let report = |bytes_done| {
            progress.send_modify(|state| {
                *state = DownloadState::InProgress {
                    bytes_done,
                    bytes_total: self.spec.archive_bytes,
                };
            });
        };
        let mut archive = File::create(&self.paths.archive).map_err(write_error)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; DOWNLOAD_BUFFER_BYTES];
        let mut throttle = ProgressThrottle::new();
        let mut bytes_done: u64 = 0;
        loop {
            if self.shutdown.is_cancelled() {
                return Err(ModelStoreError::Cancelled);
            }
            let read = match body.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(ModelStoreError::ReadBody(error)),
            };
            let chunk = &buffer[..read];
            bytes_done = bytes_done.saturating_add(chunk.len() as u64);
            if bytes_done > self.spec.archive_bytes {
                return Err(ModelStoreError::SizeMismatch {
                    expected: self.spec.archive_bytes,
                    actual: bytes_done,
                });
            }
            hasher.update(chunk);
            archive.write_all(chunk).map_err(write_error)?;
            if throttle.is_due(bytes_done) {
                report(bytes_done);
            }
        }
        report(bytes_done);
        archive.sync_all().map_err(write_error)?;
        if bytes_done != self.spec.archive_bytes {
            return Err(ModelStoreError::SizeMismatch {
                expected: self.spec.archive_bytes,
                actual: bytes_done,
            });
        }
        let digest = format!("{:x}", hasher.finalize());
        if digest != self.spec.archive_sha256 {
            return Err(ModelStoreError::DigestMismatch {
                expected: self.spec.archive_sha256,
                actual: digest,
            });
        }
        Ok(())
    }

    fn extract_model(&self) -> Result<(), ModelStoreError> {
        let read_error = |source| ModelStoreError::ReadArchive {
            path: self.paths.archive.clone(),
            source,
        };
        fs::create_dir(&self.paths.extract_dir).map_err(|source| {
            ModelStoreError::WriteModelFile {
                path: self.paths.extract_dir.clone(),
                source,
            }
        })?;
        let compressed = File::open(&self.paths.archive).map_err(read_error)?;
        let mut archive = tar::Archive::new(MultiBzDecoder::new(compressed));
        let mut extracted: Vec<(ModelFile, String)> = Vec::with_capacity(ModelFile::ALL.len());
        for entry in archive.entries().map_err(read_error)? {
            let mut entry = entry.map_err(read_error)?;
            let entry_path = entry.path().map_err(read_error)?.into_owned();
            let Some(file) = select_model_file(&entry_path, entry.header().entry_type())? else {
                continue;
            };
            if extracted.iter().any(|(seen, _)| *seen == file) {
                return Err(ModelStoreError::DuplicateArchiveEntry {
                    file_name: file.file_name(),
                });
            }
            let target = self.paths.extract_dir.join(file.file_name());
            let write_error = |source| ModelStoreError::WriteModelFile {
                path: target.clone(),
                source,
            };
            let mut output = HashingWriter::new(File::create_new(&target).map_err(write_error)?);
            let copied = io::copy(&mut entry, &mut output).map_err(write_error)?;
            let (output, digest) = output.finish();
            output.sync_all().map_err(write_error)?;
            info!(
                file = file.file_name(),
                bytes = copied,
                "extracted speech model file"
            );
            extracted.push((file, digest));
        }
        check_model_files(&self.paths.extract_dir)?;
        self.write_checksums(&extracted)
    }

    fn write_checksums(&self, extracted: &[(ModelFile, String)]) -> Result<(), ModelStoreError> {
        let path = self.paths.extract_dir.join(CHECKSUMS_FILE_NAME);
        let write_error = |source| ModelStoreError::WriteChecksums {
            path: path.clone(),
            source,
        };
        let mut output = File::create_new(&path).map_err(write_error)?;
        extracted
            .iter()
            .try_for_each(|(file, digest)| writeln!(output, "{digest} {}", file.file_name()))
            .map_err(write_error)?;
        output.sync_all().map_err(write_error)
    }

    fn install(&self) -> Result<InstalledModel, ModelStoreError> {
        let install_error = |source| ModelStoreError::InstallModelDir {
            path: self.paths.install_dir.clone(),
            source,
        };
        remove_dir_if_present(&self.paths.install_dir).map_err(install_error)?;
        fs::rename(&self.paths.extract_dir, &self.paths.install_dir).map_err(install_error)?;
        verify_model_dir(&self.paths.install_dir)
    }
}

fn select_model_file(
    entry_path: &Path,
    entry_type: EntryType,
) -> Result<Option<ModelFile>, ModelStoreError> {
    let reject = |reason| ModelStoreError::UnsafeArchiveEntry {
        entry: entry_path.to_path_buf(),
        reason,
    };
    if entry_type.is_symlink() || entry_type.is_hard_link() {
        return Err(reject(UnsafeEntryReason::Link));
    }
    if entry_path.is_absolute()
        || entry_path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(reject(UnsafeEntryReason::EscapesArchiveRoot));
    }
    let Some(file) = entry_path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(ModelFile::from_file_name)
    else {
        return Ok(None);
    };
    if !entry_type.is_file() {
        return Err(reject(UnsafeEntryReason::NotRegularFile));
    }
    Ok(Some(file))
}

fn verify_model_dir(dir: &Path) -> Result<InstalledModel, ModelStoreError> {
    check_model_files(dir)?;
    Ok(InstalledModel {
        dir: dir.to_path_buf(),
    })
}

fn check_model_files(dir: &Path) -> Result<(), ModelStoreError> {
    ModelFile::ALL.into_iter().try_for_each(|file| {
        let path = dir.join(file.file_name());
        match fs::metadata(&path) {
            Ok(metadata) if !metadata.is_file() => Err(ModelStoreError::UnsafeArchiveEntry {
                entry: path,
                reason: UnsafeEntryReason::NotRegularFile,
            }),
            Ok(metadata) if metadata.len() == 0 => Err(ModelStoreError::EmptyModelFile { path }),
            Ok(_) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                Err(ModelStoreError::MissingModelFile { path })
            }
            Err(source) => Err(ModelStoreError::InspectModelFile { path, source }),
        }
    })
}

fn recorded_digest(manifest: &str, file: ModelFile) -> Option<&str> {
    manifest.lines().find_map(|line| {
        line.split_once(' ')
            .filter(|(_, name)| *name == file.file_name())
            .map(|(digest, _)| digest)
    })
}

fn hash_file(path: &Path) -> io::Result<String> {
    let mut hashing = HashingWriter::new(io::sink());
    let copied = io::copy(&mut File::open(path)?, &mut hashing);
    copied.map(|_| hashing.finish().1)
}

/// Writes through to `inner` while computing the SHA-256 of every byte written.
struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn finish(self) -> (W, String) {
        (self.inner, format!("{:x}", self.hasher.finalize()))
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn remove_file_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

fn remove_dir_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

fn build_agent() -> Agent {
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::WebPki)
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .build();
    let config = Agent::config_builder()
        .tls_config(tls)
        .timeout_resolve(Some(NETWORK_STALL_LIMIT))
        .timeout_connect(Some(NETWORK_STALL_LIMIT))
        .timeout_send_request(Some(NETWORK_STALL_LIMIT))
        .timeout_recv_response(Some(NETWORK_STALL_LIMIT))
        .build();
    let connector = DefaultConnector::new().chain(StallLimitConnector);
    Agent::with_parts(config, connector, DefaultResolver::default())
}

/// Caps every single socket wait at [`NETWORK_STALL_LIMIT`]. ureq only offers a total budget for
/// the response body, which a 475 MB download on a slow link must not hit, so a body read from a
/// silent peer would otherwise block forever.
#[derive(Debug)]
struct StallLimitConnector;

impl Connector<Box<dyn Transport>> for StallLimitConnector {
    type Out = StallLimitTransport;

    fn connect(
        &self,
        _details: &ConnectionDetails,
        chained: Option<Box<dyn Transport>>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(StallLimitTransport))
    }
}

#[derive(Debug)]
struct StallLimitTransport(Box<dyn Transport>);

impl Transport for StallLimitTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.0.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.0.transmit_output(amount, cap_wait(timeout))
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.0.await_input(cap_wait(timeout))
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }

    fn is_tls(&self) -> bool {
        self.0.is_tls()
    }
}

fn cap_wait(timeout: NextTimeout) -> NextTimeout {
    if *timeout.after > NETWORK_STALL_LIMIT {
        NextTimeout {
            after: time::Duration::Exact(NETWORK_STALL_LIMIT),
            reason: timeout.reason,
        }
    } else {
        timeout
    }
}

struct ProgressThrottle {
    reported_at: Instant,
    reported_bytes: u64,
}

impl ProgressThrottle {
    fn new() -> Self {
        Self {
            reported_at: Instant::now(),
            reported_bytes: 0,
        }
    }

    fn is_due(&mut self, bytes_done: u64) -> bool {
        let due = self.reported_at.elapsed() >= PROGRESS_INTERVAL
            || bytes_done.saturating_sub(self.reported_bytes) >= PROGRESS_STEP_BYTES;
        if due {
            self.reported_at = Instant::now();
            self.reported_bytes = bytes_done;
        }
        due
    }
}
