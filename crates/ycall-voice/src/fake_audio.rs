//! In-memory fake [`CallAudio`] device for tests.
//!
//! It replaces the sound card: tests push 48 kHz mono 20 ms capture frames via
//! [`FakeAudio::push_capture`], a 20 ms fake ticker pulls frames from the
//! `CallAudio::spawn_ticker` closure and records them as "played", and the
//! `CallAudio::stats` counters are zero/default. [`crate::VoiceCall`] is
//! otherwise unchanged — the same supervisor, queues and mixer pump run on
//! Linux without any audio hardware.

use crate::call::{CallAudio, CallAudioStats, CallTicker};
use crate::codec::FRAME_SAMPLES;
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
}

impl CallAudio for FakeAudio {
    fn try_recv_capture(&self) -> Option<[i16; FRAME_SAMPLES]> {
        self.inner
            .capture
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop_front()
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
        // every frame the VoiceCall ticker produces.
        CallAudioStats::default()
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
