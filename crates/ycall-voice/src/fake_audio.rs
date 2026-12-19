//! In-memory fake [`CallAudio`] device for tests.
//!
//! It replaces the sound card: tests push 48 kHz mono 20 ms capture frames via
//! [`FakeAudio::push_capture`], a 20 ms fake ticker pulls frames from the
//! `CallAudio::spawn_ticker` closure and records them as "played", and the
//! `CallAudio::stats` counters are zero/default. [`crate::VoiceCall`] is
//! otherwise unchanged — the same supervisor, queues and mixer pump run on
//! Linux without any audio hardware.

use crate::call::{CallAudio, CallAudioStats, CallStreamError, CallTicker};
use crate::codec::FRAME_SAMPLES;
use crate::wallclock::now_unix_ms;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const FAKE_TICK_PERIOD: Duration = Duration::from_millis(20);

#[derive(Clone)]
pub struct FakeAudio {
    inner: Arc<FakeAudioInner>,
}

struct FakeAudioInner {
    capture: Mutex<VecDeque<[i16; FRAME_SAMPLES]>>,
    playback: Mutex<Vec<[i16; FRAME_SAMPLES]>>,
    stream_errors: Mutex<Vec<CallStreamError>>,
    stream_errors_xrun: AtomicU64,
    stream_errors_device_changed: AtomicU64,
    stream_errors_other: AtomicU64,
    output_stalled: AtomicBool,
    input_callbacks: AtomicU64,
    tick_count: AtomicU64,
}

impl Default for FakeAudio {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeAudio {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(FakeAudioInner {
                capture: Mutex::new(VecDeque::new()),
                playback: Mutex::new(Vec::new()),
                stream_errors: Mutex::new(Vec::new()),
                stream_errors_xrun: AtomicU64::new(0),
                stream_errors_device_changed: AtomicU64::new(0),
                stream_errors_other: AtomicU64::new(0),
                output_stalled: AtomicBool::new(false),
                input_callbacks: AtomicU64::new(0),
                tick_count: AtomicU64::new(0),
            }),
        }
    }

    /// Queue one captured 48 kHz mono 20 ms frame for the send task to pop.
    pub fn push_capture(&self, frame: [i16; FRAME_SAMPLES]) {
        self.inner
            .capture
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_back(frame);
    }

    pub fn capture_len(&self) -> usize {
        self.inner
            .capture
            .lock()
            .map(|queue| queue.len())
            .unwrap_or(0)
    }

    /// All frames the fake output device has consumed so far, in order.
    pub fn playback_frames(&self) -> Vec<[i16; FRAME_SAMPLES]> {
        self.inner
            .playback
            .lock()
            .map(|frames| frames.clone())
            .unwrap_or_default()
    }

    pub fn playback_len(&self) -> usize {
        self.inner
            .playback
            .lock()
            .map(|frames| frames.len())
            .unwrap_or(0)
    }

    pub fn tick_count(&self) -> u64 {
        self.inner.tick_count.load(Ordering::Relaxed)
    }

    /// Simulate a cpal stream error on this fake device. `stream` is `"输入"`
    /// or `"输出"`; `kind` is a cpal `ErrorKind` name such as
    /// `"DeviceNotAvailable"`, `"BackendError"`, `"Xrun"`. VoiceCall's
    /// supervisor picks it up on its next monitor tick.
    pub fn simulate_stream_error(
        &self,
        stream: &'static str,
        kind: &'static str,
        message: Option<&str>,
    ) {
        let wall_unix_ms = now_unix_ms();
        self.inner
            .stream_errors
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(CallStreamError {
                stream,
                kind,
                message: message.map(str::to_owned),
                elapsed_ms: 0,
                wall_unix_ms,
            });
        let counter = match kind {
            "Xrun" => &self.inner.stream_errors_xrun,
            "DeviceChanged" => &self.inner.stream_errors_device_changed,
            _ => &self.inner.stream_errors_other,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Simulate a stalled output device: the fake ticker stops producing
    /// frames (its callback/`tick_count` counter freezes) until cleared.
    pub fn set_output_stalled(&self, stalled: bool) {
        self.inner.output_stalled.store(stalled, Ordering::Relaxed);
    }
}

impl CallAudio for FakeAudio {
    fn try_recv_capture(&self) -> Option<[i16; FRAME_SAMPLES]> {
        let frame = self
            .inner
            .capture
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop_front();
        if frame.is_some() {
            self.inner.input_callbacks.fetch_add(1, Ordering::Relaxed);
        }
        frame
    }

    fn spawn_ticker(
        &self,
        mut tick: Box<dyn FnMut() -> Option<[i16; FRAME_SAMPLES]> + Send + 'static>,
    ) -> Result<Box<dyn CallTicker>, String> {
        let inner = self.inner.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let join = thread::Builder::new()
            .name("ycall-fake-ticker".into())
            .spawn(move || {
                while !stop_thread.load(Ordering::Relaxed) {
                    if inner.output_stalled.load(Ordering::Relaxed) {
                        thread::sleep(FAKE_TICK_PERIOD);
                        continue;
                    }
                    let Some(frame) = tick() else {
                        break;
                    };
                    inner.tick_count.fetch_add(1, Ordering::Relaxed);
                    inner
                        .playback
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .push(frame);
                    thread::sleep(FAKE_TICK_PERIOD);
                }
            })
            .map_err(|error| format!("无法启动 FakeAudio ticker：{error}"))?;
        Ok(Box::new(FakeTicker {
            stop,
            join: Some(join),
        }))
    }

    fn stats(&self) -> CallAudioStats {
        // No ring buffer / underrun concept: the fake ticker simply records
        // every frame the VoiceCall ticker produces. Callback counters are
        // "capture frames handed out" and "ticker ticks" so the supervisor's
        // stall watchdog works the same way as with real devices.
        let stream_errors = self
            .inner
            .stream_errors
            .lock()
            .map(|errors| errors.len() as u64)
            .unwrap_or(0);
        CallAudioStats {
            stream_errors,
            stream_errors_xrun: self.inner.stream_errors_xrun.load(Ordering::Relaxed),
            stream_errors_device_changed: self
                .inner
                .stream_errors_device_changed
                .load(Ordering::Relaxed),
            stream_errors_other: self.inner.stream_errors_other.load(Ordering::Relaxed),
            input_callbacks: self.inner.input_callbacks.load(Ordering::Relaxed),
            output_callbacks: self.inner.tick_count.load(Ordering::Relaxed),
            ..CallAudioStats::default()
        }
    }

    fn stream_error_events(&self) -> Vec<CallStreamError> {
        self.inner
            .stream_errors
            .lock()
            .map(|errors| errors.clone())
            .unwrap_or_default()
    }
}

struct FakeTicker {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl CallTicker for FakeTicker {}

impl Drop for FakeTicker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
