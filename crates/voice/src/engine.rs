// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::num::NonZeroUsize;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use sherpa_onnx::{
    OnlineModelConfig, OnlineRecognizer, OnlineRecognizerConfig, OnlineStream,
    OnlineTransducerModelConfig,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::mpsc::error::SendError;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::VoicePrepProgress;
use crate::delta::DeltaTracker;
use crate::error::{AudioRejected, VoiceError};
use crate::memory;
use crate::model::{
    DownloadState, InstalledModel, ModelFile, ModelIntegrity, ModelSpec, ModelStore,
    NEMOTRON_STREAMING,
};

const SUPPORTED_SAMPLE_RATES: RangeInclusive<u32> = 8_000..=192_000;
// The last partial chunk decodes only once a full feature window of audio follows its start, so a
// stop pads one window of silence before finishing the input.
const STOP_PADDING: Duration = NEMOTRON_STREAMING.feature_window;
// Product choices: an utterance ends after 2.4 s of silence without text, 1.2 s of silence after
// text, or 20 s of speech.
const ENDPOINT_SILENCE_WITHOUT_TEXT: Duration = Duration::from_millis(2400);
const ENDPOINT_SILENCE_AFTER_TEXT: Duration = Duration::from_millis(1200);
const ENDPOINT_MAX_UTTERANCE: Duration = Duration::from_secs(20);
// Product choices: queue about two seconds of 32 ms chunks, use at most six decoder threads, and
// release an idle recognizer after two minutes only under memory pressure.
const AUDIO_QUEUE_CHUNKS: usize = 64;
const MAX_RECOGNIZER_THREADS: i32 = 6;
const REAPER_PERIOD: Duration = Duration::from_secs(30);
const IDLE_BEFORE_RELEASE: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleRate {
    hz: i32,
    stop_padding_samples: usize,
}

impl SampleRate {
    #[must_use]
    pub fn new(hz: u32) -> Option<Self> {
        if !SUPPORTED_SAMPLE_RATES.contains(&hz) {
            return None;
        }
        let stop_padding_samples =
            u128::from(hz) * STOP_PADDING.as_millis() / Duration::from_secs(1).as_millis();
        Some(Self {
            hz: i32::try_from(hz).ok()?,
            stop_padding_samples: usize::try_from(stop_padding_samples).ok()?,
        })
    }
}

pub struct VoiceRuntime {
    models: Arc<ModelStore>,
    cache: Arc<Mutex<RecognizerCache>>,
    loading: AsyncMutex<()>,
}

impl VoiceRuntime {
    #[must_use]
    pub fn new(data_dir: &Path) -> Self {
        Self {
            models: Arc::new(ModelStore::new(data_dir, &NEMOTRON_STREAMING)),
            cache: Arc::new(Mutex::new(RecognizerCache {
                recognizer: None,
                active_sessions: 0,
                last_used: Instant::now(),
            })),
            loading: AsyncMutex::new(()),
        }
    }

    #[must_use]
    pub fn is_model_installed(&self) -> bool {
        self.models.installed().is_some()
    }

    #[must_use]
    pub fn subscribe_model_install_changes(&self) -> watch::Receiver<()> {
        self.models.subscribe_install_changes()
    }

    /// Drops the cached recognizer while no session uses it, it sat idle long enough and the host
    /// runs low on memory.
    pub fn spawn_idle_reaper(&self, shutdown: CancellationToken) -> JoinHandle<()> {
        let cache = Arc::clone(&self.cache);
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(REAPER_PERIOD);
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    _ = ticks.tick() => release_idle_recognizer(&cache),
                }
            }
        })
    }

    /// Makes the recognizer ready, downloading and loading the model when needed. A download keeps
    /// running for other callers when this future is dropped and stops only on server shutdown.
    ///
    /// # Errors
    /// Returns an error when the model cannot be downloaded, verified, installed or loaded.
    pub async fn prepare(
        &self,
        server_shutdown: &CancellationToken,
        mut on_progress: impl FnMut(VoicePrepProgress),
    ) -> Result<RecognizerLease, VoiceError> {
        if let Some(lease) = RecognizerLease::from_cache(&self.cache) {
            return Ok(lease);
        }
        let model = self
            .ensure_installed(server_shutdown, &mut on_progress)
            .await?;
        self.load(model, &mut on_progress).await
    }

    async fn ensure_installed(
        &self,
        server_shutdown: &CancellationToken,
        on_progress: &mut impl FnMut(VoicePrepProgress),
    ) -> Result<InstalledModel, VoiceError> {
        if let Some(model) = self.models.installed() {
            return Ok(model);
        }
        let mut download = self.models.subscribe_download(server_shutdown);
        loop {
            let state = download.borrow_and_update().clone();
            match state {
                DownloadState::InProgress {
                    bytes_done,
                    bytes_total,
                } => on_progress(VoicePrepProgress::Downloading {
                    bytes_done,
                    bytes_total,
                }),
                DownloadState::Finished(outcome) => {
                    return outcome.map_err(VoiceError::ModelInstall);
                }
            }
            download
                .changed()
                .await
                .map_err(VoiceError::DownloadInterrupted)?;
        }
    }

    async fn load(
        &self,
        model: InstalledModel,
        on_progress: &mut impl FnMut(VoicePrepProgress),
    ) -> Result<RecognizerLease, VoiceError> {
        let loading_turn = self.loading.lock().await;
        if let Some(lease) = RecognizerLease::from_cache(&self.cache) {
            return Ok(lease);
        }
        on_progress(VoicePrepProgress::Loading);
        let config = recognizer_config(self.models.spec(), &model)?;
        let models = Arc::clone(&self.models);
        let cache = Arc::clone(&self.cache);
        let lease = tokio::task::spawn_blocking(move || {
            let Some(recognizer) = OnlineRecognizer::create(&config) else {
                return Err(rejected_model_error(&models));
            };
            info!("speech recognizer loaded");
            Ok(RecognizerLease::cache_new(&cache, recognizer))
        })
        .await
        .map_err(VoiceError::LoadTask)?;
        drop(loading_turn);
        lease
    }
}

/// Removes the installed model only when its files no longer match their checksums, so a
/// recognizer that fails for another reason (such as low memory) does not trigger a 475 MB
/// download on every try.
fn rejected_model_error(models: &ModelStore) -> VoiceError {
    match models.check_integrity() {
        Ok(ModelIntegrity::Intact) => VoiceError::RecognizerInitFailed,
        Ok(ModelIntegrity::Corrupt(corruption)) => {
            warn!(
                error = &corruption as &dyn Error,
                "speech recognizer refused corrupted model files; removing them"
            );
            match models.invalidate_model_dir() {
                Ok(()) => VoiceError::ModelCorrupt(corruption),
                Err(error) => VoiceError::RemoveCorruptModel(error),
            }
        }
        Err(error) => VoiceError::VerifyModel(error),
    }
}

struct RecognizerCache {
    recognizer: Option<Arc<OnlineRecognizer>>,
    active_sessions: usize,
    last_used: Instant,
}

fn lock_cache(cache: &Mutex<RecognizerCache>) -> MutexGuard<'_, RecognizerCache> {
    cache.lock().unwrap_or_else(PoisonError::into_inner)
}

fn release_idle_recognizer(cache: &Mutex<RecognizerCache>) {
    let released = {
        let mut state = lock_cache(cache);
        let idle = state.recognizer.is_some()
            && state.active_sessions == 0
            && state.last_used.elapsed() >= IDLE_BEFORE_RELEASE;
        if !idle || !memory::is_high_pressure() {
            return;
        }
        state.recognizer.take()
    };
    if let Some(recognizer) = released {
        drop(recognizer);
        info!("released idle speech recognizer because host memory is low");
    }
}

/// Keeps the recognizer in use: the cache counts each lease as an active session until it drops.
pub struct RecognizerLease {
    recognizer: Arc<OnlineRecognizer>,
    cache: Arc<Mutex<RecognizerCache>>,
}

impl RecognizerLease {
    fn from_cache(cache: &Arc<Mutex<RecognizerCache>>) -> Option<Self> {
        let mut state = lock_cache(cache);
        let recognizer = Arc::clone(state.recognizer.as_ref()?);
        state.active_sessions += 1;
        Some(Self {
            recognizer,
            cache: Arc::clone(cache),
        })
    }

    fn cache_new(cache: &Arc<Mutex<RecognizerCache>>, recognizer: OnlineRecognizer) -> Self {
        let recognizer = Arc::new(recognizer);
        let mut state = lock_cache(cache);
        state.recognizer = Some(Arc::clone(&recognizer));
        state.active_sessions += 1;
        state.last_used = Instant::now();
        Self {
            recognizer,
            cache: Arc::clone(cache),
        }
    }

    #[must_use]
    pub fn start_session(self, sample_rate: SampleRate) -> VoiceSession {
        let (audio, audio_queue) = sync_channel(AUDIO_QUEUE_CHUNKS);
        let (delta_sender, deltas) = unbounded_channel();
        let worker = SessionWorker {
            stream: self.recognizer.create_stream(),
            lease: self,
            sample_rate,
            tracker: DeltaTracker::default(),
            deltas: delta_sender,
        };
        VoiceSession {
            audio,
            deltas,
            worker: tokio::task::spawn_blocking(move || worker.run(&audio_queue)),
        }
    }
}

impl Drop for RecognizerLease {
    fn drop(&mut self) {
        let mut state = lock_cache(&self.cache);
        state.active_sessions = state.active_sessions.saturating_sub(1);
        state.last_used = Instant::now();
    }
}

enum AudioCommand {
    Pcm(Vec<f32>),
    Stop,
    Cancel,
}

pub struct VoiceSession {
    audio: SyncSender<AudioCommand>,
    deltas: UnboundedReceiver<String>,
    worker: JoinHandle<()>,
}

impl VoiceSession {
    /// # Errors
    /// Returns [`AudioRejected::QueueFull`] while the recognizer is behind and
    /// [`AudioRejected::SessionEnded`] once the session stopped.
    pub fn push_audio(&self, samples: Vec<f32>) -> Result<(), AudioRejected> {
        self.audio
            .try_send(AudioCommand::Pcm(samples))
            .map_err(|rejected| match rejected {
                TrySendError::Full(_) => AudioRejected::QueueFull,
                TrySendError::Disconnected(_) => AudioRejected::SessionEnded,
            })
    }

    /// Asks the session to decode the audio still queued and the final words. Read the remaining
    /// text with [`Self::next_delta`] until it returns `None`.
    ///
    /// # Errors
    /// Returns an error when the session already ended.
    pub async fn stop(&self) -> Result<(), VoiceError> {
        match self.audio.try_send(AudioCommand::Stop) {
            Ok(()) => Ok(()),
            Err(TrySendError::Disconnected(_)) => Err(VoiceError::SessionEnded),
            Err(TrySendError::Full(stop)) => {
                let audio = self.audio.clone();
                tokio::task::spawn_blocking(move || audio.send(stop))
                    .await
                    .map_err(VoiceError::SessionTask)?
                    .map_err(|_| VoiceError::SessionEnded)
            }
        }
    }

    pub async fn next_delta(&mut self) -> Option<String> {
        self.deltas.recv().await
    }

    /// Waits until the session has stopped decoding.
    ///
    /// # Errors
    /// Returns [`VoiceError::SessionTask`] when the decoding task panicked.
    pub async fn join(self) -> Result<(), VoiceError> {
        self.worker.await.map_err(VoiceError::SessionTask)
    }

    /// Ends the session without decoding the audio still queued.
    pub fn cancel(self) {
        match self.audio.try_send(AudioCommand::Cancel) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => {}
            Err(TrySendError::Full(_)) => {
                debug!(
                    "audio queue full on cancel; the session ends once it sees the closed output"
                );
            }
        }
    }
}

struct SessionWorker {
    stream: OnlineStream,
    lease: RecognizerLease,
    sample_rate: SampleRate,
    tracker: DeltaTracker,
    deltas: UnboundedSender<String>,
}

impl SessionWorker {
    fn run(mut self, audio_queue: &Receiver<AudioCommand>) {
        while let Ok(command) = audio_queue.recv() {
            if self.deltas.is_closed() {
                return;
            }
            let delivered = match command {
                AudioCommand::Pcm(samples) => {
                    self.stream.accept_waveform(self.sample_rate.hz, &samples);
                    self.decode_available()
                }
                AudioCommand::Stop => {
                    if self.flush().is_err() {
                        debug!("dictation output closed before the final text");
                    }
                    return;
                }
                AudioCommand::Cancel => return,
            };
            if delivered.is_err() {
                return;
            }
        }
    }

    fn decode_available(&mut self) -> Result<(), SendError<String>> {
        self.decode_ready()?;
        let recognizer = &self.lease.recognizer;
        if recognizer.is_endpoint(&self.stream) {
            recognizer.reset(&self.stream);
            self.tracker.finish_segment();
        }
        Ok(())
    }

    fn decode_ready(&mut self) -> Result<(), SendError<String>> {
        let recognizer = &self.lease.recognizer;
        while recognizer.is_ready(&self.stream) {
            recognizer.decode(&self.stream);
        }
        if let Some(delta) = recognizer
            .get_result(&self.stream)
            .and_then(|result| self.tracker.update(&result.text))
        {
            self.deltas.send(delta)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), SendError<String>> {
        let silence = vec![0.0_f32; self.sample_rate.stop_padding_samples];
        self.stream.accept_waveform(self.sample_rate.hz, &silence);
        self.stream.input_finished();
        self.decode_ready()
    }
}

fn recognizer_config(
    spec: &ModelSpec,
    model: &InstalledModel,
) -> Result<OnlineRecognizerConfig, VoiceError> {
    let defaults = OnlineRecognizerConfig::default();
    let mut feat_config = defaults.feat_config;
    feat_config.sample_rate = spec.sample_rate_hz;
    feat_config.feature_dim = spec.feature_dim;
    Ok(OnlineRecognizerConfig {
        feat_config,
        model_config: OnlineModelConfig {
            transducer: OnlineTransducerModelConfig {
                encoder: Some(model_path(model, ModelFile::Encoder)?),
                decoder: Some(model_path(model, ModelFile::Decoder)?),
                joiner: Some(model_path(model, ModelFile::Joiner)?),
            },
            tokens: Some(model_path(model, ModelFile::Tokens)?),
            num_threads: recognizer_threads(),
            provider: Some("cpu".to_owned()),
            ..OnlineModelConfig::default()
        },
        decoding_method: Some("greedy_search".to_owned()),
        enable_endpoint: true,
        rule1_min_trailing_silence: ENDPOINT_SILENCE_WITHOUT_TEXT.as_secs_f32(),
        rule2_min_trailing_silence: ENDPOINT_SILENCE_AFTER_TEXT.as_secs_f32(),
        rule3_min_utterance_length: ENDPOINT_MAX_UTTERANCE.as_secs_f32(),
        ..defaults
    })
}

fn model_path(model: &InstalledModel, file: ModelFile) -> Result<String, VoiceError> {
    model
        .path(file)
        .into_os_string()
        .into_string()
        .map_err(|path| VoiceError::ModelPathNotUtf8 {
            path: PathBuf::from(path),
        })
}

fn recognizer_threads() -> i32 {
    let cpus = thread::available_parallelism().map_or_else(
        |error| {
            warn!(%error, "CPU count unavailable; the speech recognizer uses one thread");
            1
        },
        NonZeroUsize::get,
    );
    i32::try_from(cpus / 2)
        .unwrap_or(i32::MAX)
        .clamp(1, MAX_RECOGNIZER_THREADS)
}
