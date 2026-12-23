// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::{Cell, RefCell};
use std::error::Error;
use std::fmt;
use std::pin::pin;
use std::rc::Rc;

use futures_util::future::{Either, select};
use js_sys::{ArrayBuffer, Promise};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    AudioContext, AudioContextState, AudioNode, AudioWorklet, AudioWorkletNode, ChannelCountMode,
    ChannelInterpretation, DomException, MediaDevices, MediaStream, MediaStreamConstraints,
    MediaStreamTrack, MediaTrackConstraints, MessageEvent, MessagePort,
};

use crate::wake_lock::ScreenWakeLockGuard;

const WORKLET_MODULE_URL: &str = "/assets/voice-worklet.js";
const WORKLET_PROCESSOR: &str = "voice-capture";
const AUTO_RESUME_DEADLINE_MS: i32 = 350;

// Product decision: the level meter spans -60 dBFS (room silence) to -12 dBFS (loud speech).
const METER_FLOOR_DB: f32 = -60.0;
const METER_CEILING_DB: f32 = -12.0;

#[wasm_bindgen]
extern "C" {
    type WorkletFrame;

    #[wasm_bindgen(method, getter)]
    fn pcm(this: &WorkletFrame) -> JsValue;

    #[wasm_bindgen(method, getter)]
    fn level(this: &WorkletFrame) -> f32;
}

pub struct CaptureFrame {
    pub pcm: ArrayBuffer,
    pub meter: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureError {
    InsecureContext,
    Unsupported,
    PermissionDenied,
    AutoplayBlocked,
    NoMicrophone,
    MicrophoneBusy,
    MicrophoneFailed,
    AudioSetupFailed,
}

impl fmt::Display for CaptureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InsecureContext => "HTTPS or localhost required for microphone access",
            Self::Unsupported => "Browser does not support audio capture",
            Self::PermissionDenied => "Microphone access blocked in site settings",
            Self::AutoplayBlocked => "Tap or press a key to resume dictation",
            Self::NoMicrophone => "No microphone detected",
            Self::MicrophoneBusy => "Microphone is busy or unavailable",
            Self::MicrophoneFailed => "Unable to open microphone",
            Self::AudioSetupFailed => "Audio capture failed to start",
        })
    }
}

impl Error for CaptureError {}

pub struct PendingCapture {
    resources: Rc<CaptureResources>,
    devices: MediaDevices,
    worklet: AudioWorklet,
    resumed: Promise,
}

pub struct CaptureGuard(Rc<CaptureResources>);

impl CaptureGuard {
    pub fn release(&self) {
        self.0.release();
    }
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        self.0.release();
    }
}

pub fn begin_capture() -> Result<(PendingCapture, CaptureGuard), CaptureError> {
    let window = web_sys::window().ok_or(CaptureError::Unsupported)?;
    if !window.is_secure_context() {
        return Err(CaptureError::InsecureContext);
    }
    let devices = window
        .navigator()
        .media_devices()
        .map_err(|cause| unsupported("navigator.mediaDevices", &cause))?;
    if devices.is_undefined() {
        return Err(CaptureError::Unsupported);
    }
    let context =
        AudioContext::new().map_err(|cause| audio_setup_failed("AudioContext", &cause))?;
    let guard = CaptureGuard(Rc::new(CaptureResources {
        context,
        microphone: RefCell::new(None),
        graph: RefCell::new(None),
        wake_lock: RefCell::new(None),
        released: Cell::new(false),
    }));
    let worklet = guard
        .0
        .context
        .audio_worklet()
        .map_err(|cause| unsupported("AudioContext.audioWorklet", &cause))?;
    if worklet.is_undefined() {
        return Err(CaptureError::Unsupported);
    }
    let resumed = guard
        .0
        .context
        .resume()
        .map_err(|cause| audio_setup_failed("AudioContext.resume", &cause))?;
    guard.0.adopt_wake_lock(ScreenWakeLockGuard::acquire());
    let pending = PendingCapture {
        resources: Rc::clone(&guard.0),
        devices,
        worklet,
        resumed,
    };
    Ok((pending, guard))
}

impl PendingCapture {
    pub async fn finish(
        self,
        on_frame: impl FnMut(CaptureFrame) + 'static,
    ) -> Result<(), CaptureError> {
        self.finish_mode(on_frame, false).await
    }

    pub async fn finish_auto_resume(
        self,
        on_frame: impl FnMut(CaptureFrame) + 'static,
    ) -> Result<(), CaptureError> {
        self.finish_mode(on_frame, true).await
    }

    async fn finish_mode(
        self,
        on_frame: impl FnMut(CaptureFrame) + 'static,
        auto_resume: bool,
    ) -> Result<(), CaptureError> {
        let started = self.start_streaming(on_frame, auto_resume).await;
        if self.resources.released.get() {
            return Ok(());
        }
        started
    }

    async fn start_streaming(
        &self,
        on_frame: impl FnMut(CaptureFrame) + 'static,
        auto_resume: bool,
    ) -> Result<(), CaptureError> {
        let stream = match open_microphone(&self.devices).await {
            Ok(stream) => stream,
            Err(CaptureError::PermissionDenied) if auto_resume => {
                return Err(CaptureError::AutoplayBlocked);
            }
            Err(error) => return Err(error),
        };
        self.resources.adopt_microphone(&stream);
        let module = self
            .worklet
            .add_module(WORKLET_MODULE_URL)
            .map_err(|cause| audio_setup_failed("audioWorklet.addModule", &cause))?;
        await_promise(module, "audioWorklet.addModule").await?;
        let graph = CaptureGraph::connect(&self.resources.context, &stream, on_frame)?;
        self.resources.adopt_graph(graph);
        if auto_resume {
            await_auto_resume(&self.resources.context, self.resumed.clone()).await
        } else {
            await_promise(self.resumed.clone(), "AudioContext.resume").await
        }
    }
}

async fn await_auto_resume(context: &AudioContext, resumed: Promise) -> Result<(), CaptureError> {
    if context.state() == AudioContextState::Running {
        return Ok(());
    }
    let resume_fut = pin!(JsFuture::from(resumed));
    let timeout_fut = pin!(wait_deadline_ms(AUTO_RESUME_DEADLINE_MS));
    match select(resume_fut, timeout_fut).await {
        Either::Left((Ok(_), _)) if context.state() == AudioContextState::Running => Ok(()),
        Either::Left((Ok(_) | Err(_), _)) | Either::Right(((), _)) => {
            if context.state() == AudioContextState::Running {
                Ok(())
            } else {
                Err(CaptureError::AutoplayBlocked)
            }
        }
    }
}

async fn wait_deadline_ms(delay_ms: i32) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let done = Rc::new(Cell::new(false));
    let waker_slot: Rc<RefCell<Option<std::task::Waker>>> = Rc::new(RefCell::new(None));
    let done_cb = Rc::clone(&done);
    let waker_cb = Rc::clone(&waker_slot);
    let callback = Closure::<dyn FnMut()>::new(move || {
        done_cb.set(true);
        if let Some(waker) = waker_cb.borrow_mut().take() {
            waker.wake();
        }
    });
    let Ok(handle) = window.set_timeout_with_callback_and_timeout_and_arguments_0(
        callback.as_ref().unchecked_ref(),
        delay_ms,
    ) else {
        return;
    };
    std::future::poll_fn(|cx| {
        if done.get() {
            std::task::Poll::Ready(())
        } else {
            let _prev = waker_slot.borrow_mut().replace(cx.waker().clone());
            std::task::Poll::Pending
        }
    })
    .await;
    window.clear_timeout_with_handle(handle);
    drop(callback);
}

struct CaptureResources {
    context: AudioContext,
    microphone: RefCell<Option<MediaStream>>,
    graph: RefCell<Option<CaptureGraph>>,
    wake_lock: RefCell<Option<ScreenWakeLockGuard>>,
    released: Cell<bool>,
}

impl CaptureResources {
    fn adopt_wake_lock(&self, wake_lock: ScreenWakeLockGuard) {
        if self.released.get() {
            wake_lock.release();
        } else {
            drop(self.wake_lock.replace(Some(wake_lock)));
        }
    }

    fn adopt_microphone(&self, stream: &MediaStream) {
        if self.released.get() {
            stop_tracks(stream);
        } else {
            drop(self.microphone.replace(Some(stream.clone())));
        }
    }

    fn adopt_graph(&self, graph: CaptureGraph) {
        if !self.released.get() {
            drop(self.graph.replace(Some(graph)));
        }
    }

    fn release(&self) {
        if self.released.replace(true) {
            return;
        }
        if let Some(wake_lock) = self.wake_lock.take() {
            wake_lock.release();
        }
        drop(self.graph.take());
        if let Some(stream) = self.microphone.take() {
            stop_tracks(&stream);
        }
        match self.context.close() {
            Ok(_closes_in_background) => {}
            Err(cause) => warn_browser_failure("AudioContext.close", &cause),
        }
    }
}

fn stop_tracks(stream: &MediaStream) {
    stream
        .get_tracks()
        .iter()
        .filter_map(|track| track.dyn_into::<MediaStreamTrack>().ok())
        .for_each(|track| track.stop());
}

struct CaptureGraph {
    nodes: [AudioNode; 3],
    port: MessagePort,
    _on_frame: Closure<dyn FnMut(MessageEvent)>,
}

impl CaptureGraph {
    fn connect(
        context: &AudioContext,
        stream: &MediaStream,
        mut on_frame: impl FnMut(CaptureFrame) + 'static,
    ) -> Result<Self, CaptureError> {
        let source = context
            .create_media_stream_source(stream)
            .map_err(|cause| audio_setup_failed("createMediaStreamSource", &cause))?;
        let processor = AudioWorkletNode::new(context, WORKLET_PROCESSOR)
            .map_err(|cause| audio_setup_failed("AudioWorkletNode", &cause))?;
        processor.set_channel_count(1);
        processor.set_channel_count_mode(ChannelCountMode::Explicit);
        processor.set_channel_interpretation(ChannelInterpretation::Speakers);
        let silencer = context
            .create_gain()
            .map_err(|cause| audio_setup_failed("createGain", &cause))?;
        silencer.gain().set_value(0.0);
        let nodes: [AudioNode; 3] = [source.into(), processor.clone().into(), silencer.into()];
        let destination: AudioNode = context.destination().into();
        for (from, to) in nodes.iter().zip(nodes.iter().skip(1).chain([&destination])) {
            from.connect_with_audio_node(to)
                .map(|_returned_destination_for_chaining| ())
                .map_err(|cause| audio_setup_failed("AudioNode.connect", &cause))?;
        }
        let port = processor
            .port()
            .map_err(|cause| audio_setup_failed("AudioWorkletNode.port", &cause))?;
        let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
            if let Some(frame) = read_worklet_frame(event.data()) {
                on_frame(frame);
            }
        });
        port.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        Ok(Self {
            nodes,
            port,
            _on_frame: on_message,
        })
    }
}

impl Drop for CaptureGraph {
    fn drop(&mut self) {
        self.port.set_onmessage(None);
        self.port.close();
        for node in &self.nodes {
            if let Err(cause) = node.disconnect() {
                warn_browser_failure("AudioNode.disconnect", &cause);
            }
        }
    }
}

async fn open_microphone(devices: &MediaDevices) -> Result<MediaStream, CaptureError> {
    let track = MediaTrackConstraints::new();
    track.set_channel_count_i32(1);
    track.set_echo_cancellation_bool(false);
    track.set_noise_suppression_bool(false);
    track.set_auto_gain_control_bool(false);
    let constraints = MediaStreamConstraints::new();
    constraints.set_audio_media_track_constraints(&track);
    let request = devices
        .get_user_media_with_constraints(&constraints)
        .map_err(|cause| classify_microphone_error(&cause))?;
    let stream = JsFuture::from(request)
        .await
        .map_err(|cause| classify_microphone_error(&cause))?;
    stream
        .dyn_into::<MediaStream>()
        .map_err(|cause| audio_setup_failed("getUserMedia result", &cause))
}

async fn await_promise(promise: Promise, step: &'static str) -> Result<(), CaptureError> {
    JsFuture::from(promise)
        .await
        .map(|_settled_value_unused| ())
        .map_err(|cause| audio_setup_failed(step, &cause))
}

fn read_worklet_frame(data: JsValue) -> Option<CaptureFrame> {
    let frame = data.unchecked_into::<WorkletFrame>();
    let pcm = frame.pcm().dyn_into::<ArrayBuffer>().ok()?;
    Some(CaptureFrame {
        pcm,
        meter: meter_from_rms(frame.level()),
    })
}

fn meter_from_rms(rms: f32) -> f32 {
    if !rms.is_finite() || rms <= 0.0 {
        return 0.0;
    }
    let decibels = 20.0 * rms.log10();
    ((decibels - METER_FLOOR_DB) / (METER_CEILING_DB - METER_FLOOR_DB)).clamp(0.0, 1.0)
}

fn classify_microphone_error(cause: &JsValue) -> CaptureError {
    warn_browser_failure("getUserMedia", cause);
    let name = cause.dyn_ref::<DomException>().map(DomException::name);
    match name.as_deref() {
        Some("NotAllowedError" | "PermissionDeniedError" | "SecurityError") => {
            CaptureError::PermissionDenied
        }
        Some("NotFoundError" | "DevicesNotFoundError" | "OverconstrainedError") => {
            CaptureError::NoMicrophone
        }
        Some("NotReadableError" | "TrackStartError" | "AbortError") => CaptureError::MicrophoneBusy,
        _ => CaptureError::MicrophoneFailed,
    }
}

fn unsupported(step: &'static str, cause: &JsValue) -> CaptureError {
    warn_browser_failure(step, cause);
    CaptureError::Unsupported
}

fn audio_setup_failed(step: &'static str, cause: &JsValue) -> CaptureError {
    warn_browser_failure(step, cause);
    CaptureError::AudioSetupFailed
}

pub fn warn_browser_failure(step: &'static str, cause: &JsValue) {
    web_sys::console::warn_2(
        &JsValue::from_str(&format!("voice dictation: {step} failed")),
        cause,
    );
}
