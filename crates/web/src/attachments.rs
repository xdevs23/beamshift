// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::VecDeque;
use std::fmt;

use beamshift_contracts::{ATTACHMENT_FILENAME_HEADER, AttachmentUploadResponse};
use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{File, ProgressEvent, XmlHttpRequest};

use crate::api::{ClientApiError, encode_path_segment, parse_server_error};
use crate::float_convert::float_to_u32;
use crate::url_state::Stage;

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
        cause: ClientApiError,
    },
    TerminalDisconnected,
    FoldersSkipped,
    UploadCancelled,
}

impl AttachmentNotice {
    const fn is_error(&self) -> bool {
        !matches!(self, Self::UploadCancelled)
    }
}

impl fmt::Display for AttachmentNotice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UploadFailed { file_name, cause } => write!(formatter, "{file_name}: {cause}"),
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
        stage: Memo<Stage>,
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
        let _cancels_when_terminal_target_changes =
            Effect::new(move |previous: Option<(Stage, Option<String>)>| {
                let target = (stage.get(), active_tab_id.get());
                if previous.is_some_and(|before| before != target)
                    && controller.take_batch().is_some()
                {
                    controller.notify(&AttachmentNotice::UploadCancelled);
                }
                target
            });
        on_cleanup(move || controller.cancel());
        controller
    }

    /// Registers where finished uploads type their paths until the calling component unmounts.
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

    /// Uploads `files` to the terminal tab, appending them to the batch already running there.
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
                match FileUpload::send(&tab_id, &file, self, id) {
                    Ok(request) => self.batch.update_value(|slot| {
                        if let Some(batch) = slot.as_mut().filter(|batch| batch.id == id) {
                            batch.current = Some(InFlightFile {
                                file,
                                _request: request,
                            });
                        }
                    }),
                    Err(cause) => self.end_batch(Some(AttachmentNotice::UploadFailed {
                        file_name: file.name(),
                        cause,
                    })),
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

    fn handle_file_finished(self, id: u64, outcome: Result<String, ClientApiError>) {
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
    _request: FileUpload,
}

struct FileUpload {
    xhr: XmlHttpRequest,
    _on_progress: Closure<dyn FnMut(ProgressEvent)>,
    _on_load: Closure<dyn FnMut()>,
    _on_error: Closure<dyn FnMut()>,
}

impl FileUpload {
    fn send(
        tab_id: &str,
        file: &File,
        controller: AttachmentController,
        batch_id: u64,
    ) -> Result<Self, ClientApiError> {
        let xhr = XmlHttpRequest::new().map_err(|_| ClientApiError::RequestBuild)?;
        let url = format!("/api/tabs/{}/attachments", encode_path_segment(tab_id));
        xhr.open("POST", &url)
            .map_err(|_| ClientApiError::RequestBuild)?;
        let encoded_name = js_sys::encode_uri_component(&file.name())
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

        let on_progress = Closure::<dyn FnMut(ProgressEvent)>::new(move |event: ProgressEvent| {
            controller.handle_progress(batch_id, event.loaded());
        });
        let finished_xhr = xhr.clone();
        let on_load = Closure::<dyn FnMut()>::new(move || {
            controller.handle_file_finished(batch_id, read_upload_response(&finished_xhr));
        });
        let on_error = Closure::<dyn FnMut()>::new(move || {
            controller.handle_file_finished(batch_id, Err(ClientApiError::Network));
        });
        xhr.upload()
            .map_err(|_| ClientApiError::RequestBuild)?
            .set_onprogress(Some(on_progress.as_ref().unchecked_ref()));
        xhr.set_onload(Some(on_load.as_ref().unchecked_ref()));
        xhr.set_onerror(Some(on_error.as_ref().unchecked_ref()));

        let request = Self {
            xhr,
            _on_progress: on_progress,
            _on_load: on_load,
            _on_error: on_error,
        };
        request
            .xhr
            .send_with_opt_blob(Some(file))
            .map_err(|_| ClientApiError::Network)?;
        Ok(request)
    }
}

impl Drop for FileUpload {
    fn drop(&mut self) {
        self.xhr.set_onload(None);
        self.xhr.set_onerror(None);
        match self.xhr.upload() {
            Ok(upload) => upload.set_onprogress(None),
            Err(cause) => warn_attachment_failure("upload progress detach", &cause),
        }
        if self.xhr.ready_state() != XmlHttpRequest::DONE
            && let Err(cause) = self.xhr.abort()
        {
            warn_attachment_failure("upload cancel", &cause);
        }
    }
}

fn read_upload_response(xhr: &XmlHttpRequest) -> Result<String, ClientApiError> {
    let status = xhr.status().map_err(|_| ClientApiError::InvalidResponse)?;
    let body = xhr
        .response_text()
        .ok()
        .flatten()
        .ok_or(ClientApiError::InvalidResponse)?;
    if !(200..300).contains(&status) {
        return Err(parse_server_error(status, &body));
    }
    serde_json::from_str::<AttachmentUploadResponse>(&body)
        .map(|response| response.path)
        .map_err(|_| ClientApiError::InvalidResponse)
}

fn whole_percent(part: f64, whole: f64) -> u8 {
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
