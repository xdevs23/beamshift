// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::rc::Rc;

use beamshift_contracts::{ATTACHMENT_FILENAME_HEADER, AttachmentUploadResponse};
use leptos::prelude::*;
use serde::de::DeserializeOwned;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{File, ProgressEvent, XmlHttpRequest};

use crate::api::{ClientApiError, encode_path_segment, parse_server_error};
use crate::float_convert::float_to_u32;
use crate::timer::BrowserTimer;

const STALL_NOTICE_MS: i32 = 8_000;
const STALL_GIVE_UP_MS: i32 = 25_000;
const RESPONSE_STALL_NOTICE_MS: i32 = 15_000;
const RESPONSE_GIVE_UP_MS: i32 = 90_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadProgressHealth {
    Active,
    Stalled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadError {
    Request(ClientApiError),
    Stalled,
}

impl fmt::Display for UploadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request(cause) => cause.fmt(formatter),
            Self::Stalled => formatter.write_str("Upload stalled — check connection and retry"),
        }
    }
}

impl Error for UploadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Request(cause) => Some(cause),
            Self::Stalled => None,
        }
    }
}

impl From<ClientApiError> for UploadError {
    fn from(cause: ClientApiError) -> Self {
        Self::Request(cause)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AttachmentPhase {
    Idle,
    Uploading { bytes_sent: f64, bytes_total: f64 },
}

impl AttachmentPhase {
    pub const fn is_uploading(self) -> bool {
        matches!(self, Self::Uploading { .. })
    }

    pub fn uploaded_percent(self) -> Option<u8> {
        match self {
            Self::Idle => None,
            Self::Uploading {
                bytes_sent,
                bytes_total,
            } => Some(whole_percent(bytes_sent, bytes_total)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AttachmentNotice {
    UploadFailed {
        file_name: String,
        cause: UploadError,
    },
    UploadStalled {
        file_name: String,
    },
    TerminalDisconnected,
    FoldersSkipped,
    UploadCancelled,
}

impl AttachmentNotice {
    const fn is_error(&self) -> bool {
        !matches!(self, Self::UploadCancelled | Self::UploadStalled { .. })
    }
}

impl fmt::Display for AttachmentNotice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UploadFailed { file_name, cause } => write!(formatter, "{file_name}: {cause}"),
            Self::UploadStalled { file_name } => {
                write!(formatter, "{file_name}: upload stalled, check connection")
            }
            Self::TerminalDisconnected => {
                formatter.write_str("Terminal disconnected before paths could be inserted")
            }
            Self::FoldersSkipped => formatter.write_str("Folders can't be uploaded"),
            Self::UploadCancelled => formatter.write_str("Upload cancelled"),
        }
    }
}

#[derive(Clone, Copy)]
pub struct AttachmentController {
    pub phase: ReadSignal<AttachmentPhase>,
    set_phase: WriteSignal<AttachmentPhase>,
    batch: StoredValue<Option<UploadBatch>, LocalStorage>,
    last_batch_id: StoredValue<u64>,
    terminal: StoredValue<Option<TerminalInput>>,
    last_terminal_id: StoredValue<u64>,
    show_toast: Callback<(String, bool)>,
}

impl AttachmentController {
    pub fn new(
        in_terminal: Memo<bool>,
        active_tab_id: Memo<Option<String>>,
        show_toast: Callback<(String, bool)>,
    ) -> Self {
        let (phase, set_phase) = signal(AttachmentPhase::Idle);
        let controller = Self {
            phase,
            set_phase,
            batch: StoredValue::new_local(None),
            last_batch_id: StoredValue::new(0),
            terminal: StoredValue::new(None),
            last_terminal_id: StoredValue::new(0),
            show_toast,
        };
        let cancel_on_target_change =
            Effect::new(move |previous: Option<(bool, Option<String>)>| {
                let target = (in_terminal.get(), active_tab_id.get());
                if previous.is_some_and(|before| before != target)
                    && controller.take_batch().is_some()
                {
                    controller.notify(&AttachmentNotice::UploadCancelled);
                }
                target
            });
        on_cleanup(move || {
            cancel_on_target_change.stop();
            controller.cancel();
        });
        controller
    }

    pub fn connect_terminal(self, insert_text: Callback<String, bool>) {
        let id = self.last_terminal_id.get_value().wrapping_add(1);
        self.last_terminal_id.set_value(id);
        self.terminal
            .set_value(Some(TerminalInput { id, insert_text }));
        on_cleanup(move || {
            self.terminal.update_value(|slot| {
                if slot.is_some_and(|input| input.id == id) {
                    *slot = None;
                }
            });
        });
    }

    pub fn attach_files(self, tab_id: &str, files: Vec<File>) {
        if files.is_empty() {
            return;
        }
        let added_bytes: f64 = files.iter().map(|file| file.size()).sum();
        let appended = self
            .batch
            .try_update_value(|slot| {
                slot.as_mut()
                    .filter(|batch| batch.tab_id == tab_id)
                    .map(|batch| {
                        batch.pending.extend(files.iter().cloned());
                        batch.bytes_total += added_bytes;
                        batch.progress()
                    })
            })
            .flatten();
        if let Some(progress) = appended {
            self.set_phase.set(progress);
            return;
        }

        self.cancel();
        let id = self.last_batch_id.get_value().wrapping_add(1);
        self.last_batch_id.set_value(id);
        self.batch.set_value(Some(UploadBatch {
            id,
            tab_id: tab_id.to_owned(),
            pending: files.into(),
            paths: Vec::new(),
            bytes_finished: 0.0,
            bytes_total: added_bytes,
            current: None,
        }));
        self.set_phase.set(AttachmentPhase::Uploading {
            bytes_sent: 0.0,
            bytes_total: added_bytes,
        });
        self.upload_next(id);
    }

    pub fn cancel(self) {
        drop(self.take_batch());
    }

    pub fn report_folders_skipped(self) {
        self.notify(&AttachmentNotice::FoldersSkipped);
    }

    fn take_batch(self) -> Option<UploadBatch> {
        let ended = self.batch.try_update_value(Option::take).flatten();
        self.set_idle();
        ended
    }

    fn upload_next(self, id: u64) {
        let step = self
            .batch
            .try_update_value(|slot| {
                let batch = slot.as_mut().filter(|batch| batch.id == id)?;
                Some(match batch.pending.pop_front() {
                    Some(file) => BatchStep::Send {
                        tab_id: batch.tab_id.clone(),
                        file,
                    },
                    None => BatchStep::Finish,
                })
            })
            .flatten();
        match step {
            Some(BatchStep::Send { tab_id, file }) => {
                let url = format!("/api/tabs/{}/attachments", encode_path_segment(&tab_id));
                let file_name = file.name();
                match StreamingFileUpload::send::<AttachmentUploadResponse>(
                    &url,
                    &file,
                    &file_name,
                    move |loaded, _| self.handle_progress(id, loaded),
                    move |health| self.handle_health(id, health),
                    move |outcome| {
                        self.handle_file_finished(id, outcome.map(|resp| resp.path));
                    },
                ) {
                    Ok(request) => self.batch.update_value(|slot| {
                        if let Some(batch) = slot.as_mut().filter(|batch| batch.id == id) {
                            batch.current = Some(InFlightFile {
                                file,
                                _request: request,
                            });
                        }
                    }),
                    Err(cause) => {
                        self.end_batch(Some(AttachmentNotice::UploadFailed { file_name, cause }));
                    }
                }
            }
            Some(BatchStep::Finish) => self.end_batch(None),
            None => {}
        }
    }

    fn handle_progress(self, id: u64, loaded: f64) {
        let progress = self
            .batch
            .try_with_value(|slot| {
                let batch = slot.as_ref().filter(|batch| batch.id == id)?;
                let current_size = batch.current.as_ref()?.file.size();
                Some(AttachmentPhase::Uploading {
                    bytes_sent: batch.bytes_finished + loaded.clamp(0.0, current_size),
                    bytes_total: batch.bytes_total,
                })
            })
            .flatten();
        if let Some(progress) = progress {
            self.set_phase.set(progress);
        }
    }

    fn handle_health(self, id: u64, health: UploadProgressHealth) {
        if health == UploadProgressHealth::Active {
            return;
        }
        let stalled_name = self
            .batch
            .try_with_value(|slot| {
                let batch = slot.as_ref().filter(|batch| batch.id == id)?;
                Some(batch.current.as_ref()?.file.name())
            })
            .flatten();
        if let Some(file_name) = stalled_name {
            self.notify(&AttachmentNotice::UploadStalled { file_name });
        }
    }

    fn handle_file_finished(self, id: u64, outcome: Result<String, UploadError>) {
        let finished = self
            .batch
            .try_update_value(|slot| {
                let batch = slot.as_mut().filter(|batch| batch.id == id)?;
                let current = batch.current.take()?;
                let file_name = current.file.name();
                Some(match outcome {
                    Ok(path) => {
                        batch.paths.push(path);
                        batch.bytes_finished += current.file.size();
                        Ok(batch.progress())
                    }
                    Err(cause) => Err(AttachmentNotice::UploadFailed { file_name, cause }),
                })
            })
            .flatten();
        match finished {
            Some(Ok(progress)) => {
                self.set_phase.set(progress);
                self.upload_next(id);
            }
            Some(Err(failure)) => self.end_batch(Some(failure)),
            None => {}
        }
    }

    fn end_batch(self, failure: Option<AttachmentNotice>) {
        let Some(batch) = self.take_batch() else {
            return;
        };
        let inserted = batch.paths.is_empty() || self.insert_paths(&batch.paths);
        match failure {
            Some(failure) => self.notify(&failure),
            None if !inserted => self.notify(&AttachmentNotice::TerminalDisconnected),
            None => {}
        }
    }

    fn insert_paths(self, paths: &[String]) -> bool {
        self.terminal
            .try_get_value()
            .flatten()
            .is_some_and(|terminal| terminal.insert_text.run(paths.join("\n")))
    }

    fn notify(self, notice: &AttachmentNotice) {
        self.show_toast.run((notice.to_string(), notice.is_error()));
    }

    fn set_idle(self) {
        if self.phase.with_untracked(|phase| phase.is_uploading()) {
            self.set_phase.set(AttachmentPhase::Idle);
        }
    }
}

#[derive(Clone, Copy)]
struct TerminalInput {
    id: u64,
    insert_text: Callback<String, bool>,
}

enum BatchStep {
    Send { tab_id: String, file: File },
    Finish,
}

struct UploadBatch {
    id: u64,
    tab_id: String,
    pending: VecDeque<File>,
    paths: Vec<String>,
    bytes_finished: f64,
    bytes_total: f64,
    current: Option<InFlightFile>,
}

impl UploadBatch {
    const fn progress(&self) -> AttachmentPhase {
        AttachmentPhase::Uploading {
            bytes_sent: self.bytes_finished,
            bytes_total: self.bytes_total,
        }
    }
}

struct InFlightFile {
    file: File,
    _request: StreamingFileUpload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SilenceVerdict {
    Stalled,
    GiveUp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UploadStage {
    SendingBytes,
    WaitingForResponse,
}

#[derive(Debug, Clone, Copy)]
struct UploadStallTracker {
    bytes_loaded: f64,
    stage: UploadStage,
    health: UploadProgressHealth,
}

impl UploadStallTracker {
    const fn new() -> Self {
        Self {
            bytes_loaded: 0.0,
            stage: UploadStage::SendingBytes,
            health: UploadProgressHealth::Active,
        }
    }

    const fn allowed_silence_ms(self) -> i32 {
        let (notice_ms, give_up_ms) = match self.stage {
            UploadStage::SendingBytes => (STALL_NOTICE_MS, STALL_GIVE_UP_MS),
            UploadStage::WaitingForResponse => (RESPONSE_STALL_NOTICE_MS, RESPONSE_GIVE_UP_MS),
        };
        match self.health {
            UploadProgressHealth::Active => notice_ms,
            UploadProgressHealth::Stalled => give_up_ms - notice_ms,
        }
    }

    const fn record_all_bytes_sent(&mut self) {
        self.stage = UploadStage::WaitingForResponse;
        self.health = UploadProgressHealth::Active;
    }

    fn record_loaded(&mut self, loaded: f64) -> bool {
        let advanced = loaded > self.bytes_loaded;
        if advanced {
            self.bytes_loaded = loaded;
            self.health = UploadProgressHealth::Active;
        }
        advanced
    }

    const fn record_silence(&mut self) -> SilenceVerdict {
        match self.health {
            UploadProgressHealth::Active => {
                self.health = UploadProgressHealth::Stalled;
                SilenceVerdict::Stalled
            }
            UploadProgressHealth::Stalled => SilenceVerdict::GiveUp,
        }
    }
}

struct UploadWatchdog {
    timer: BrowserTimer,
    tracker: UploadStallTracker,
}

impl UploadWatchdog {
    fn start(
        on_health: Rc<dyn Fn(UploadProgressHealth)>,
        on_give_up: impl Fn() + 'static,
    ) -> Result<Rc<RefCell<Self>>, ClientApiError> {
        let window = web_sys::window().ok_or(ClientApiError::NoWindow)?;
        let watchdog = Rc::new_cyclic(|weak| {
            RefCell::new(Self {
                timer: BrowserTimer::new(
                    &window,
                    weak,
                    |watchdog: &mut Self| Some(&mut watchdog.timer),
                    move |watchdog| {
                        let verdict = watchdog.borrow_mut().record_silence();
                        match verdict {
                            SilenceVerdict::Stalled => on_health(UploadProgressHealth::Stalled),
                            SilenceVerdict::GiveUp => on_give_up(),
                        }
                    },
                ),
                tracker: UploadStallTracker::new(),
            })
        });
        watchdog.borrow_mut().arm();
        Ok(watchdog)
    }

    fn arm(&mut self) {
        if let Err(cause) = self.timer.arm(self.tracker.allowed_silence_ms()) {
            warn_attachment_failure("upload stall timer", &cause);
        }
    }

    fn record_loaded(&mut self, loaded: f64) -> bool {
        let advanced = self.tracker.record_loaded(loaded);
        if advanced {
            self.arm();
        }
        advanced
    }

    fn record_all_bytes_sent(&mut self) {
        self.tracker.record_all_bytes_sent();
        self.arm();
    }

    fn record_silence(&mut self) -> SilenceVerdict {
        let verdict = self.tracker.record_silence();
        if verdict == SilenceVerdict::Stalled {
            self.arm();
        }
        verdict
    }

    fn cancel(&mut self) {
        self.timer.cancel();
    }
}

type FinishCallback<T> = Box<dyn FnOnce(Result<T, UploadError>)>;

struct UploadCompletion<T> {
    xhr: XmlHttpRequest,
    on_finish: RefCell<Option<FinishCallback<T>>>,
}

impl<T: DeserializeOwned + 'static> UploadCompletion<T> {
    fn finish(&self, watchdog: &RefCell<UploadWatchdog>, outcome: Result<T, UploadError>) {
        watchdog.borrow_mut().cancel();
        let callback = self.on_finish.take();
        if let Some(callback) = callback {
            callback(outcome);
        }
    }

    fn give_up(&self) {
        let callback = self.on_finish.take();
        abort_upload(&self.xhr);
        if let Some(callback) = callback {
            callback(Err(UploadError::Stalled));
        }
    }

    fn finish_handler(
        self: &Rc<Self>,
        watchdog: &Rc<RefCell<UploadWatchdog>>,
        read_outcome: impl Fn(&XmlHttpRequest) -> Result<T, UploadError> + 'static,
    ) -> Closure<dyn FnMut()> {
        let completion = Rc::clone(self);
        let watchdog = Rc::clone(watchdog);
        Closure::new(move || completion.finish(&watchdog, read_outcome(&completion.xhr)))
    }
}

pub(crate) struct StreamingFileUpload {
    xhr: XmlHttpRequest,
    watchdog: Rc<RefCell<UploadWatchdog>>,
    _on_progress: Closure<dyn FnMut(ProgressEvent)>,
    _on_all_bytes_sent: Closure<dyn FnMut()>,
    _on_load: Closure<dyn FnMut()>,
    _on_connection_lost: Closure<dyn FnMut()>,
}

impl StreamingFileUpload {
    pub(crate) fn send<T: DeserializeOwned + 'static>(
        url: &str,
        file: &File,
        file_name: &str,
        on_progress: impl FnMut(f64, f64) + 'static,
        on_health: impl Fn(UploadProgressHealth) + 'static,
        on_finish: impl FnOnce(Result<T, UploadError>) + 'static,
    ) -> Result<Self, UploadError> {
        let xhr = open_upload_request(url, file_name)?;
        let upload = xhr.upload().map_err(|_| ClientApiError::RequestBuild)?;
        let on_health: Rc<dyn Fn(UploadProgressHealth)> = Rc::new(on_health);
        let completion = Rc::new(UploadCompletion {
            xhr: xhr.clone(),
            on_finish: RefCell::new(Some(Box::new(on_finish))),
        });
        let stuck_completion = Rc::clone(&completion);
        let watchdog = UploadWatchdog::start(Rc::clone(&on_health), move || {
            stuck_completion.give_up();
        })?;

        let on_all_bytes_sent_cb = all_bytes_sent_handler(&watchdog, Rc::clone(&on_health));
        let on_progress_cb = progress_handler(&watchdog, on_health, file.size(), on_progress);
        let on_load_cb = completion.finish_handler(&watchdog, |xhr| Ok(read_upload_response(xhr)?));
        let on_connection_lost_cb =
            completion.finish_handler(&watchdog, |_| Err(ClientApiError::Network.into()));
        upload.set_onprogress(Some(on_progress_cb.as_ref().unchecked_ref()));
        upload.set_onload(Some(on_all_bytes_sent_cb.as_ref().unchecked_ref()));
        xhr.set_onload(Some(on_load_cb.as_ref().unchecked_ref()));
        xhr.set_onerror(Some(on_connection_lost_cb.as_ref().unchecked_ref()));
        xhr.set_onabort(Some(on_connection_lost_cb.as_ref().unchecked_ref()));

        let request = Self {
            xhr,
            watchdog,
            _on_progress: on_progress_cb,
            _on_all_bytes_sent: on_all_bytes_sent_cb,
            _on_load: on_load_cb,
            _on_connection_lost: on_connection_lost_cb,
        };
        request
            .xhr
            .send_with_opt_blob(Some(file))
            .map_err(|_| ClientApiError::Network)?;
        Ok(request)
    }
}

impl Drop for StreamingFileUpload {
    fn drop(&mut self) {
        self.watchdog.borrow_mut().cancel();
        self.xhr.set_onload(None);
        self.xhr.set_onerror(None);
        self.xhr.set_onabort(None);
        match self.xhr.upload() {
            Ok(upload) => {
                upload.set_onprogress(None);
                upload.set_onload(None);
            }
            Err(cause) => warn_attachment_failure("upload progress detach", &cause),
        }
        if self.xhr.ready_state() != XmlHttpRequest::DONE {
            abort_upload(&self.xhr);
        }
    }
}

fn open_upload_request(url: &str, file_name: &str) -> Result<XmlHttpRequest, ClientApiError> {
    let xhr = XmlHttpRequest::new().map_err(|_| ClientApiError::RequestBuild)?;
    xhr.open("POST", url)
        .map_err(|_| ClientApiError::RequestBuild)?;
    let encoded_name = js_sys::encode_uri_component(file_name)
        .as_string()
        .ok_or(ClientApiError::RequestBuild)?;
    for (name, value) in [
        (ATTACHMENT_FILENAME_HEADER, encoded_name.as_str()),
        ("Content-Type", "application/octet-stream"),
        ("Accept", "application/json"),
    ] {
        xhr.set_request_header(name, value)
            .map_err(|_| ClientApiError::RequestBuild)?;
    }
    Ok(xhr)
}

fn progress_handler(
    watchdog: &Rc<RefCell<UploadWatchdog>>,
    on_health: Rc<dyn Fn(UploadProgressHealth)>,
    file_size: f64,
    mut on_progress: impl FnMut(f64, f64) + 'static,
) -> Closure<dyn FnMut(ProgressEvent)> {
    let watchdog = Rc::clone(watchdog);
    let fallback_total = file_size.max(0.0);
    Closure::new(move |event: ProgressEvent| {
        let total = if event.length_computable() {
            event.total()
        } else {
            fallback_total
        };
        let loaded = event.loaded();
        let advanced = watchdog.borrow_mut().record_loaded(loaded);
        if advanced {
            on_health(UploadProgressHealth::Active);
        }
        on_progress(loaded, total);
    })
}

fn all_bytes_sent_handler(
    watchdog: &Rc<RefCell<UploadWatchdog>>,
    on_health: Rc<dyn Fn(UploadProgressHealth)>,
) -> Closure<dyn FnMut()> {
    let watchdog = Rc::clone(watchdog);
    Closure::new(move || {
        watchdog.borrow_mut().record_all_bytes_sent();
        on_health(UploadProgressHealth::Active);
    })
}

fn abort_upload(xhr: &XmlHttpRequest) {
    if let Err(cause) = xhr.abort() {
        warn_attachment_failure("upload cancel", &cause);
    }
}

fn read_upload_response<T: DeserializeOwned>(xhr: &XmlHttpRequest) -> Result<T, ClientApiError> {
    let status = xhr.status().map_err(|_| ClientApiError::InvalidResponse)?;
    let body = xhr
        .response_text()
        .ok()
        .flatten()
        .ok_or(ClientApiError::InvalidResponse)?;
    if !(200..300).contains(&status) {
        return Err(parse_server_error(status, &body));
    }
    serde_json::from_str::<T>(&body).map_err(|_| ClientApiError::InvalidResponse)
}

pub(crate) fn whole_percent(part: f64, whole: f64) -> u8 {
    if whole <= 0.0 {
        return 0;
    }
    let percent = ((part / whole) * 100.0).floor().clamp(0.0, 100.0);
    u8::try_from(float_to_u32(percent)).unwrap_or(100)
}

fn warn_attachment_failure(step: &'static str, cause: &JsValue) {
    web_sys::console::warn_2(
        &JsValue::from_str(&format!("file attachment: {step} failed")),
        cause,
    );
}

#[cfg(test)]
mod tests {
    use super::{
        RESPONSE_GIVE_UP_MS, RESPONSE_STALL_NOTICE_MS, STALL_GIVE_UP_MS, STALL_NOTICE_MS,
        SilenceVerdict, UploadProgressHealth, UploadStallTracker,
    };

    #[test]
    fn silent_upload_is_marked_stalled_before_it_is_given_up() {
        let mut tracker = UploadStallTracker::new();
        let notice_after = tracker.allowed_silence_ms();
        assert_eq!(notice_after, STALL_NOTICE_MS);
        assert_eq!(tracker.record_silence(), SilenceVerdict::Stalled);
        assert_eq!(tracker.health, UploadProgressHealth::Stalled);
        assert_eq!(
            notice_after + tracker.allowed_silence_ms(),
            STALL_GIVE_UP_MS
        );
        assert_eq!(tracker.record_silence(), SilenceVerdict::GiveUp);
    }

    #[test]
    fn only_newly_sent_bytes_recover_a_stalled_upload() {
        let mut tracker = UploadStallTracker::new();
        assert!(!tracker.record_loaded(0.0));
        assert!(tracker.record_loaded(512.0));
        assert_eq!(tracker.record_silence(), SilenceVerdict::Stalled);

        assert!(!tracker.record_loaded(512.0));
        assert_eq!(tracker.health, UploadProgressHealth::Stalled);

        assert!(tracker.record_loaded(513.0));
        assert_eq!(tracker.health, UploadProgressHealth::Active);
        assert_eq!(tracker.record_silence(), SilenceVerdict::Stalled);
    }

    #[test]
    fn fully_sent_upload_waits_longer_for_the_server_before_it_is_given_up() {
        let mut tracker = UploadStallTracker::new();
        assert!(tracker.record_loaded(512.0));
        assert_eq!(tracker.record_silence(), SilenceVerdict::Stalled);

        tracker.record_all_bytes_sent();
        assert_eq!(tracker.health, UploadProgressHealth::Active);
        let notice_after = tracker.allowed_silence_ms();
        assert_eq!(notice_after, RESPONSE_STALL_NOTICE_MS);
        assert_eq!(tracker.record_silence(), SilenceVerdict::Stalled);
        assert_eq!(
            notice_after + tracker.allowed_silence_ms(),
            RESPONSE_GIVE_UP_MS
        );
        assert_eq!(tracker.record_silence(), SilenceVerdict::GiveUp);
        assert!(tracker.allowed_silence_ms() > STALL_GIVE_UP_MS);
    }
}
