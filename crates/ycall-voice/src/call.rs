//! VoiceCall: wires the control connection's `voice_endpoint` event to a
//! [`VoiceSession`] handshake, `controls` (send/receive on), a capture/encode/
//! send task, a receive task and a water-level driven playback ticker that
//! feeds the [`Mixer`] into the audio device.
//!
//! Layering:
//! * pure logic — [`CallState`] (phase + mute/deafen/PTT gates), [`VadGate`]
//!   (energy VAD + hangover), [`SendScheduler`] (pre-roll + seq/ts),
//!   [`PlaybackPump`] (ticker-thread mixer pump) — unit-tested everywhere;
//! * [`CallAudio`] — the minimal audio seam. Real devices are implemented for
//!   `ycall-audio`'s `AudioIo` on Windows; tests use [`FakeAudio`];
//! * [`VoiceCall`] — the supervisor thread, bounded queues and lifecycle.
//!
//! Bounded queues between threads:
//! * capture queue (10 frames) — audio callback → send task, owned by `AudioIo`;
//! * receive queue (default 64 frames) — receive task → ticker thread;
//! * slot-update queue (8 entries) — connection watcher → ticker thread;
//! * playback ring (6 frames, target 3) — ticker → output callback, `AudioIo`.
//!
//! The receive task stamps `Instant::now()` immediately after `recv()`
//! returns and queues `(AudioFrame, Instant)`; the ticker passes that arrival
//! unchanged to `Mixer::push`. Taking the timestamp in the ticker would
//! quantise jitter estimation to the ticker cadence and break the adaptive
//! playout delay.

use crate::arrival_dump::{ArrivalDumpHandle, ArrivalSink};
use crate::codec::{DEFAULT_BITRATE, FRAME_SAMPLES, VoiceEncoder};
use crate::dump::{DumpCounters, DumpHandle, DumpSink};
use crate::events::{
    JitterEvent, JitterEventConfig, JitterEventDetector, JitterEventKind, JitterSample,
    format_jitter_event,
};
use crate::fec::{FecBudget, FecConfig};
use crate::mixer::{Mixer, MixerConfig, MixerStats, MixerTotals};
use crate::session::{AudioFrame, RttStats, RttTracker, VoiceSession};
use crate::wallclock::{format_unix_ms_utc, now_unix_ms};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use ycall_core::{
    Command, Connection, Identity, ReconnectPolicy, ReconnectStatus, Status, VoiceEndpoint,
};

/// Default capacity of the bounded receive → ticker queue (frames of 20 ms).
pub const DEFAULT_RECV_QUEUE_FRAMES: usize = 64;
/// Capacity of the bounded slot-update queue (latest snapshots win).
pub const SLOT_QUEUE_FRAMES: usize = 8;
/// How often the supervisor polls `Connection::status_since`.
const CONNECTION_POLL: Duration = Duration::from_millis(50);
/// Capture polling wake-up granularity (the cadence is the capture queue).
const CAPTURE_POLL: Duration = Duration::from_millis(1);
/// How often the supervisor sends an encrypted PING carrying a probe token.
const RTT_PROBE_INTERVAL: Duration = Duration::from_secs(1);
const SEND_MODE_VAD: u8 = 0;
const SEND_MODE_PTT: u8 = 1;
/// 1 s at 20 ms per frame.
const RMS_WINDOW_FRAMES: usize = 50;

pub const DEFAULT_VAD_RMS_THRESHOLD: u16 = 60;
pub const DEFAULT_VAD_HANGOVER_FRAMES: u32 = 15;
pub const DEFAULT_PRE_ROLL_FRAMES: usize = 3;
pub const DEFAULT_PTT_RELEASE_DELAY_MS: u32 = 100;
pub const DEFAULT_DEVICE_STALL_TIMEOUT: Duration = Duration::from_secs(2);
pub const DEFAULT_DEVICE_STALL_GRACE: Duration = Duration::from_secs(3);

// ---------------------------------------------------------------------------
// Pure state machine (phase + mute/deafen gates)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum CallPhase {
    #[default]
    Idle = 0,
    /// Started; waiting for the Connection's `voice_endpoint` event.
    WaitingEndpoint = 1,
    /// Noise handshake / controls in progress.
    Handshaking = 2,
    /// Handshake + controls done, audio streams & threads running.
    Live = 3,
    Stopped = 4,
    Failed = 5,
    /// Control or UDP media was lost; audio devices stay open, sending is
    /// paused and playback emits silence while the session is rebuilt.
    Reconnecting = 6,
}

impl CallPhase {
    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Idle,
            1 => Self::WaitingEndpoint,
            2 => Self::Handshaking,
            3 => Self::Live,
            4 => Self::Stopped,
            5 => Self::Failed,
            6 => Self::Reconnecting,
            _ => Self::Failed,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::WaitingEndpoint => "WaitingEndpoint",
            Self::Handshaking => "Handshaking",
            Self::Live => "Live",
            Self::Stopped => "Stopped",
            Self::Failed => "Failed",
            Self::Reconnecting => "Reconnecting",
        }
    }
}

/// Lock-free call state: atomic phase plus the local mute/deafen flags.
/// Shared by the supervisor, the send task and the ticker thread.
#[derive(Debug)]
pub struct CallState {
    phase: AtomicU8,
    muted: AtomicBool,
    deafened: AtomicBool,
    /// 0 = VAD gating, 1 = push-to-talk gating.
    send_mode: AtomicU8,
    ptt_pressed: AtomicBool,
}

impl Default for CallState {
    fn default() -> Self {
        Self::new()
    }
}

impl CallState {
    pub fn new() -> Self {
        Self {
            phase: AtomicU8::new(CallPhase::Idle as u8),
            muted: AtomicBool::new(false),
            deafened: AtomicBool::new(false),
            send_mode: AtomicU8::new(SEND_MODE_VAD),
            ptt_pressed: AtomicBool::new(false),
        }
    }

    pub fn phase(&self) -> CallPhase {
        CallPhase::from_u8(self.phase.load(Ordering::Acquire))
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn is_deafened(&self) -> bool {
        self.deafened.load(Ordering::Relaxed)
    }

    /// Mute is local: it stops sending audio packets but the session,
    /// keepalive, receive path and playback stay alive.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// Deafen is local: playback emits silence frames while receive/mixer keep
    /// running, so undeafen resumes immediately.
    pub fn set_deafened(&self, deafened: bool) {
        self.deafened.store(deafened, Ordering::Relaxed);
    }

    /// Switch between VAD-gated sending (false) and push-to-talk (true).
    pub fn set_ptt_mode(&self, ptt: bool) {
        self.send_mode.store(
            if ptt { SEND_MODE_PTT } else { SEND_MODE_VAD },
            Ordering::Relaxed,
        );
    }

    pub fn is_ptt_mode(&self) -> bool {
        self.send_mode.load(Ordering::Relaxed) == SEND_MODE_PTT
    }

    /// PTT key state: true = pressed (sending), false = released. Only has an
    /// effect while in PTT mode; VAD mode ignores it.
    pub fn set_ptt(&self, pressed: bool) {
        self.ptt_pressed.store(pressed, Ordering::Relaxed);
    }

    pub fn is_ptt_pressed(&self) -> bool {
        self.ptt_pressed.load(Ordering::Relaxed)
    }

    fn transition(&self, from: CallPhase, to: CallPhase) -> bool {
        self.phase
            .compare_exchange(from as u8, to as u8, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// `Idle → WaitingEndpoint`.
    pub fn begin(&self) -> bool {
        self.transition(CallPhase::Idle, CallPhase::WaitingEndpoint)
    }

    /// `WaitingEndpoint → Handshaking` (the `voice_endpoint` event arrived).
    pub fn endpoint_received(&self) -> bool {
        self.transition(CallPhase::WaitingEndpoint, CallPhase::Handshaking)
    }

    /// `Handshaking → Live` (handshake + controls + audio + threads ready).
    pub fn session_ready(&self) -> bool {
        self.transition(CallPhase::Handshaking, CallPhase::Live)
    }

    /// `Live → Reconnecting` when control or UDP media is lost.
    pub fn reconnect(&self) -> bool {
        self.transition(CallPhase::Live, CallPhase::Reconnecting)
    }

    /// `Reconnecting → Live` after a fresh UDP/Noise session is established.
    pub fn recovered(&self) -> bool {
        self.transition(CallPhase::Reconnecting, CallPhase::Live)
    }

    /// Any active phase → Failed.
    pub fn fail(&self) -> bool {
        loop {
            let current = self.phase();
            if matches!(
                current,
                CallPhase::Failed | CallPhase::Stopped | CallPhase::Idle
            ) {
                return false;
            }
            if self.transition(current, CallPhase::Failed) {
                return true;
            }
        }
    }

    /// Any phase except Stopped → Stopped (idempotent).
    pub fn stop(&self) -> bool {
        loop {
            let current = self.phase();
            if current == CallPhase::Stopped {
                return true;
            }
            if self.transition(current, CallPhase::Stopped) {
                return true;
            }
        }
    }

    /// Ticker keeps running (emitting silence) until the call is stopping.
    pub fn is_stopping(&self) -> bool {
        matches!(self.phase(), CallPhase::Stopped | CallPhase::Failed)
    }

    /// Whether the send task may encode & send this captured frame.
    pub fn audio_send_enabled(&self) -> bool {
        self.phase() == CallPhase::Live && !self.is_muted()
    }

    /// Whether the ticker should output the mixed frame (false while deafened).
    pub fn audio_play_enabled(&self) -> bool {
        self.phase() == CallPhase::Live && !self.is_deafened()
    }
}

/// Combined send decision used by the send task: session/mute gate AND the
/// content gate (VAD or PTT). Pure, unit-tested.
fn send_allowed(state: &CallState, content_gate: bool) -> bool {
    state.audio_send_enabled() && content_gate
}

// ---------------------------------------------------------------------------
// Send-side gating: energy VAD (+ hangover + pre-roll), PTT (+ release delay)
// ---------------------------------------------------------------------------

/// Simple energy-gate VAD configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VadConfig {
    pub enabled: bool,
    /// Frame RMS (i16 units, 0..=32767) at or above which a frame counts as
    /// speech. `call --vad-threshold` sets this.
    pub rms_threshold: u16,
    /// How many below-threshold frames are still sent after speech ends.
    pub hangover_frames: u32,
    /// Recent captured frames re-sent in order before the triggering frame when
    /// sending opens (pre-roll). 0 disables pre-roll.
    pub pre_roll_frames: usize,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            rms_threshold: DEFAULT_VAD_RMS_THRESHOLD,
            hangover_frames: DEFAULT_VAD_HANGOVER_FRAMES,
            pre_roll_frames: DEFAULT_PRE_ROLL_FRAMES,
        }
    }
}

/// RMS of one 20 ms frame in i16 units (0..=32767).
fn frame_rms(frame: &[i16; FRAME_SAMPLES]) -> u16 {
    let sum: f64 = frame
        .iter()
        .map(|&sample| {
            let value = f64::from(sample);
            value * value
        })
        .sum();
    (sum / FRAME_SAMPLES as f64)
        .sqrt()
        .round()
        .clamp(0.0, f64::from(u16::MAX)) as u16
}

/// Sliding 1-second window of per-frame input RMS (for `--vad-threshold` tuning).
struct RmsMeter {
    window: VecDeque<u16>,
}

impl RmsMeter {
    fn new() -> Self {
        Self {
            window: VecDeque::with_capacity(RMS_WINDOW_FRAMES),
        }
    }

    /// Push the newest frame RMS and return the maximum over the last 1 second
    /// (last 50 frames, or fewer at the start).
    fn push(&mut self, rms: u16) -> u16 {
        self.window.push_back(rms);
        while self.window.len() > RMS_WINDOW_FRAMES {
            self.window.pop_front();
        }
        self.window.iter().copied().max().unwrap_or(0)
    }
}

/// Energy-threshold VAD with hangover. `update(rms)` returns whether the gate
/// is open for this frame.
struct VadGate {
    config: VadConfig,
    open: bool,
    below_run: u32,
}

impl VadGate {
    fn new(config: VadConfig) -> Self {
        Self {
            config,
            open: false,
            below_run: 0,
        }
    }

    fn reset(&mut self) {
        self.open = false;
        self.below_run = 0;
    }

    fn update(&mut self, rms: u16) -> bool {
        if !self.config.enabled {
            self.open = true;
            self.below_run = 0;
            return true;
        }
        if rms >= self.config.rms_threshold {
            self.open = true;
            self.below_run = 0;
            true
        } else if self.open {
            // Hangover: keep sending a few below-threshold frames so word
            // endings are not chopped off.
            if self.below_run < self.config.hangover_frames {
                self.below_run += 1;
                true
            } else {
                self.open = false;
                false
            }
        } else {
            false
        }
    }
}

fn release_delay_frames(release_delay_ms: u32) -> u32 {
    if release_delay_ms == 0 {
        0
    } else {
        release_delay_ms.div_ceil(20)
    }
}

/// Push-to-talk gate: sends while pressed, plus a configurable short hold after
/// release (default 100 ms = 5 frames) so trailing syllables are not cut.
struct PttGate {
    release_frames: u32,
    hold: u32,
}

impl PttGate {
    fn new(release_delay_ms: u32) -> Self {
        Self {
            release_frames: release_delay_frames(release_delay_ms),
            hold: 0,
        }
    }

    fn reset(&mut self) {
        self.hold = 0;
    }

    fn update(&mut self, pressed: bool) -> bool {
        if pressed {
            self.hold = self.release_frames;
            true
        } else if self.hold > 0 {
            self.hold -= 1;
            true
        } else {
            false
        }
    }
}

/// One frame ready to encode & send (carries its capture-clock seq/ts).
#[derive(Clone, Debug, PartialEq, Eq)]
struct OutgoingFrame {
    /// Monotonic capture-frame index (0, 1, 2, …; not sent on the wire). Used
    /// by `--dump-sent` to place each frame on the capture clock.
    index: u32,
    seq: u16,
    ts: u32,
    pcm: [i16; FRAME_SAMPLES],
}

/// Assigns capture-clock `(seq, ts)` to every captured frame and manages the
/// pre-roll buffer. `push(frame, emit)` returns the frames to send in order:
///
/// * while closed: frames are kept in a ring of the last `pre_roll_frames`;
/// * when sending opens: the buffered pre-roll frames go first, in order,
///   followed by the current frame. Their seq/ts are those assigned at capture
///   time, so they are contiguous (`k-pre_roll ..= k`) even though the earlier
///   frames were not sent when captured;
/// * while open: just the current frame.
struct SendScheduler {
    next_index: u32,
    sending: bool,
    pre_roll: VecDeque<OutgoingFrame>,
    pre_roll_frames: usize,
}

impl SendScheduler {
    fn new(pre_roll_frames: usize) -> Self {
        Self {
            next_index: 0,
            sending: false,
            pre_roll: VecDeque::with_capacity(pre_roll_frames.max(1)),
            pre_roll_frames,
        }
    }

    /// Returns `(frames_to_send_in_order, pre_roll_frames_flushed)`.
    fn push(&mut self, pcm: [i16; FRAME_SAMPLES], emit: bool) -> (Vec<OutgoingFrame>, usize) {
        let index = self.next_index;
        self.next_index = self.next_index.wrapping_add(1);
        let current = OutgoingFrame {
            index,
            seq: index as u16,
            ts: index.wrapping_mul(FRAME_SAMPLES as u32),
            pcm,
        };
        if emit {
            let mut out = Vec::with_capacity(self.pre_roll.len() + 1);
            let flushed = if self.sending {
                self.pre_roll.clear();
                0
            } else {
                let count = self.pre_roll.len();
                out.extend(self.pre_roll.drain(..));
                count
            };
            out.push(current);
            self.sending = true;
            (out, flushed)
        } else {
            self.sending = false;
            if self.pre_roll_frames > 0 {
                while self.pre_roll.len() >= self.pre_roll_frames {
                    self.pre_roll.pop_front();
                }
                self.pre_roll.push_back(current);
            }
            (Vec::new(), 0)
        }
    }

    /// During a reconnect drop retained pre-roll so audio captured while there
    /// was no media session is not flushed into the next session.
    fn discard_for_reconnect(&mut self) {
        self.sending = false;
        self.pre_roll.clear();
    }
}

// ---------------------------------------------------------------------------
// Stream-error classification
// ---------------------------------------------------------------------------

/// One backend stream error, as reported to VoiceCall's supervisor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallStreamError {
    /// `"输入"` or `"输出"`.
    pub stream: &'static str,
    /// cpal `ErrorKind` name, e.g. `DeviceNotAvailable` / `BackendError` / `Xrun`.
    pub kind: &'static str,
    pub message: Option<String>,
    /// Milliseconds since the audio streams were created (0 for simulated errors).
    pub elapsed_ms: u32,
    /// Wall-clock time of the error (UTC ms since the Unix epoch).
    pub wall_unix_ms: u64,
}

/// `Xrun` (an underrun/overrun; 5a real runs show one benign startup input
/// Xrun every time) and `DeviceChanged` (cpal auto-rerouted, stream alive) are
/// not fatal. Every other stream error puts the call into `Failed`.
pub fn is_fatal_stream_error(kind: &str) -> bool {
    !matches!(kind, "Xrun" | "DeviceChanged")
}

// ---------------------------------------------------------------------------
// Audio seam (real devices on Windows, in-memory fake in tests)
// ---------------------------------------------------------------------------

/// The audio statistics VoiceCall consumes from its audio backend.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CallAudioStats {
    pub ring_level_frames: f32,
    pub ring_level_min_frames: f32,
    pub ring_level_max_frames: f32,
    pub underruns: u64,
    pub captured_frames: u64,
    pub capture_dropped_frames: u64,
    pub stream_errors: u64,
    /// cpal `ErrorKind` breakdown of `stream_errors`.
    pub stream_errors_xrun: u64,
    pub stream_errors_device_changed: u64,
    pub stream_errors_other: u64,
    /// Backend event-log slots dropped because the fixed log was full.
    pub stream_error_events_dropped: u32,
    /// cpal data-callback counts (for the stream-stall watchdog).
    pub input_callbacks: u64,
    pub output_callbacks: u64,
    /// Device-side latency inputs: last callback frame counts and native rates.
    /// Zero on the in-memory FakeAudio.
    pub input_callback_frames_last: u32,
    pub output_callback_frames_last: u32,
    pub input_sample_rate: u32,
    pub output_sample_rate: u32,
    /// Resampler delay in 48 kHz frames (0 when not resampling).
    pub input_resampler_delay_frames: u32,
    pub output_resampler_delay_frames: u32,
}

/// Handle to a running ticker; dropping it stops and joins the ticker thread.
pub trait CallTicker: Send {}

/// Minimal audio seam of [`VoiceCall`]: capture queue + water-level ticker +
/// stats. The real implementation wraps `ycall_audio::AudioIo` on Windows;
/// [`crate::fake_audio::FakeAudio`] is the in-memory test device.
pub trait CallAudio: Send + Sync + 'static {
    /// Pop one captured 48 kHz mono 20 ms frame (the capture queue's pace is
    /// the send cadence).
    fn try_recv_capture(&self) -> Option<[i16; FRAME_SAMPLES]>;

    /// Start the water-level playback ticker. `tick` returns `Some(frame)` to
    /// write into the playback ring, or `None` when the content is finished
    /// (the ticker then stops).
    fn spawn_ticker(
        &self,
        tick: Box<dyn FnMut() -> Option<[i16; FRAME_SAMPLES]> + Send + 'static>,
    ) -> Result<Box<dyn CallTicker>, String>;

    fn stats(&self) -> CallAudioStats;

    /// Stream errors recorded by the backend (oldest first). The supervisor
    /// classifies new entries: `Xrun`/`DeviceChanged` are benign, everything
    /// else fails the call with the reported reason.
    fn stream_error_events(&self) -> Vec<CallStreamError>;
}

#[cfg(windows)]
impl CallAudio for ycall_audio::AudioIo {
    fn try_recv_capture(&self) -> Option<[i16; FRAME_SAMPLES]> {
        ycall_audio::AudioIo::try_recv_capture(self)
    }

    fn spawn_ticker(
        &self,
        tick: Box<dyn FnMut() -> Option<[i16; FRAME_SAMPLES]> + Send + 'static>,
    ) -> Result<Box<dyn CallTicker>, String> {
        let handle = ycall_audio::AudioIo::spawn_ticker(self, tick)?;
        Ok(Box::new(handle))
    }

    fn stats(&self) -> CallAudioStats {
        let stats = ycall_audio::AudioIo::stats(self);
        CallAudioStats {
            ring_level_frames: stats.ring_level_frames,
            ring_level_min_frames: stats.ring_level_min_frames,
            ring_level_max_frames: stats.ring_level_max_frames,
            underruns: stats.underruns,
            captured_frames: stats.captured_frames,
            capture_dropped_frames: stats.capture_dropped_frames,
            stream_errors: stats.stream_errors,
            stream_errors_xrun: stats.stream_errors_xrun,
            stream_errors_device_changed: stats.stream_errors_device_changed,
            stream_errors_other: stats.stream_errors_other,
            stream_error_events_dropped: ycall_audio::AudioIo::stream_error_events_dropped(self),
            input_callbacks: stats.input_callback_count,
            output_callbacks: stats.output_callback_count,
            input_callback_frames_last: stats.input_callback_frames_last,
            output_callback_frames_last: stats.output_callback_frames_last,
            input_sample_rate: stats.input.as_ref().map_or(0, |info| info.sample_rate),
            output_sample_rate: stats.output.as_ref().map_or(0, |info| info.sample_rate),
            input_resampler_delay_frames: ycall_audio::AudioIo::input_resampler_delay_frames(self)
                as u32,
            output_resampler_delay_frames: ycall_audio::AudioIo::output_resampler_delay_frames(self)
                as u32,
        }
    }

    fn stream_error_events(&self) -> Vec<CallStreamError> {
        ycall_audio::AudioIo::stream_error_events(self)
            .into_iter()
            .map(|event| CallStreamError {
                stream: event.stream,
                kind: event.kind,
                message: event.message,
                elapsed_ms: event.elapsed_ms,
                wall_unix_ms: event.wall_unix_ms,
            })
            .collect()
    }
}

#[cfg(windows)]
impl CallTicker for ycall_audio::TickerHandle {}

// ---------------------------------------------------------------------------
// Ticker-thread mixer pump
// ---------------------------------------------------------------------------

/// Snapshot of the mixer/audio side published by the ticker thread each tick.
#[derive(Clone, Debug, Default)]
struct CallSnapshot {
    jitter_target_delay_ms: Option<u32>,
    jitter_buffered_packets: usize,
    jitter_buffered_packets_max: usize,
    jitter_buffered_packets_max_speaker: usize,
    deafened_output_frames: u64,
    mixer_totals: MixerTotals,
    mixer_stats: MixerStats,
    underruns: u64,
    capture_dropped_frames: u64,
    ring_level_frames: f32,
    ring_level_min_frames: f32,
    ring_level_max_frames: f32,
    input_callbacks: u64,
    output_callbacks: u64,
    input_callback_frames_last: u32,
    output_callback_frames_last: u32,
    input_sample_rate: u32,
    output_sample_rate: u32,
    input_resampler_delay_frames: u32,
    output_resampler_delay_frames: u32,
}

/// Owned by the ticker thread: the Mixer plus the receiving end of the bounded
/// frame queue `(AudioFrame, arrival Instant)` and the slot-update queue.
struct PlaybackPump {
    mixer: Mixer,
    frame_rx: Receiver<(AudioFrame, Instant)>,
    slot_rx: Receiver<Vec<u8>>,
    /// Historical maximum of the buffered jitter-buffer packet count.
    jitter_buffered_packets_max: usize,
    /// Frames written to the playback ring as silence because of deafen.
    deafened_output_frames: u64,
}

impl PlaybackPump {
    fn new(
        mixer_config: MixerConfig,
        frame_rx: Receiver<(AudioFrame, Instant)>,
        slot_rx: Receiver<Vec<u8>>,
    ) -> Self {
        Self {
            mixer: Mixer::with_config(mixer_config),
            frame_rx,
            slot_rx,
            jitter_buffered_packets_max: 0,
            deafened_output_frames: 0,
        }
    }

    /// Discard the old session's receive backlog/decoder/jitter state while
    /// keeping the audio device, playback ring and ticker running.
    fn reset(&mut self, mixer_config: MixerConfig) {
        self.mixer = Mixer::with_config(mixer_config);
        while self.frame_rx.try_recv().is_ok() {}
        self.jitter_buffered_packets_max = 0;
    }

    /// Drain the queues, then produce this tick's 20 ms frame.
    ///
    /// `now` is only the playout clock for `Mixer::tick`. Incoming frames are
    /// pushed with the arrival `Instant` stamped by the receive task right
    /// after `session.recv()` returned — never with the ticker time.
    fn tick(&mut self, now: Instant, deafened: bool) -> [i16; FRAME_SAMPLES] {
        while let Ok(slots) = self.slot_rx.try_recv() {
            self.mixer.set_slots(&slots);
        }
        while let Ok((frame, arrival)) = self.frame_rx.try_recv() {
            self.mixer.push(frame, arrival);
        }
        let buffered = self.mixer.jitter_buffered_packets();
        self.jitter_buffered_packets_max = self.jitter_buffered_packets_max.max(buffered);
        let mixed = self.mixer.tick(now);
        if deafened {
            self.deafened_output_frames += 1;
            [0i16; FRAME_SAMPLES]
        } else {
            mixed
        }
    }

    fn snapshot(&self, audio: &CallAudioStats) -> CallSnapshot {
        CallSnapshot {
            jitter_target_delay_ms: self.mixer.max_target_delay_ms(),
            jitter_buffered_packets: self.mixer.jitter_buffered_packets(),
            jitter_buffered_packets_max: self.jitter_buffered_packets_max,
            jitter_buffered_packets_max_speaker: self.mixer.max_speaker_buffered_packets(),
            deafened_output_frames: self.deafened_output_frames,
            mixer_totals: self.mixer.totals(),
            mixer_stats: self.mixer.stats().clone(),
            underruns: audio.underruns,
            capture_dropped_frames: audio.capture_dropped_frames,
            ring_level_frames: audio.ring_level_frames,
            ring_level_min_frames: audio.ring_level_min_frames,
            ring_level_max_frames: audio.ring_level_max_frames,
            input_callbacks: audio.input_callbacks,
            output_callbacks: audio.output_callbacks,
            input_callback_frames_last: audio.input_callback_frames_last,
            output_callback_frames_last: audio.output_callback_frames_last,
            input_sample_rate: audio.input_sample_rate,
            output_sample_rate: audio.output_sample_rate,
            input_resampler_delay_frames: audio.input_resampler_delay_frames,
            output_resampler_delay_frames: audio.output_resampler_delay_frames,
        }
    }
}

// ---------------------------------------------------------------------------
// Config / stats
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct CallConfig {
    /// Bounded receive → ticker queue capacity in 20 ms frames.
    pub recv_queue_frames: usize,
    pub mixer: MixerConfig,
    pub vad: VadConfig,
    /// Start in push-to-talk mode (only send while `set_ptt(true)`).
    pub ptt_mode: bool,
    /// How long sending continues after PTT is released (default 100 ms).
    pub ptt_release_delay_ms: u32,
    /// No-callback watchdog: fail after this long without a callback.
    pub device_stall_timeout: Duration,
    /// No-callback watchdog is disabled for this long after the call goes Live.
    pub device_stall_grace: Duration,
    /// Diagnostic: write every frame handed to the Opus encoder (pre-roll and
    /// PTT/VAD-released frames included; skipped frames zero-filled on the
    /// capture clock) as a 48 kHz mono 16-bit WAV. Written by a dedicated
    /// thread behind a bounded queue.
    pub dump_sent: Option<PathBuf>,
    /// Diagnostic: write every mixed frame handed to the playback ring as a
    /// 48 kHz mono 16-bit WAV (dedicated writer thread + bounded queue).
    pub dump_mix: Option<PathBuf>,
    /// Diagnostic: write one CSV row per received AUDIO frame, recorded
    /// **before** the bounded receive queue (arrival_us,seq,ts,epoch,len,slot,
    /// payload_b64 = original Opus packet). Dedicated writer thread + bounded
    /// queue. The file contains real voice payloads: keep it under `_smoke/`
    /// (gitignored via `*.arrivals.csv`).
    pub dump_arrivals: Option<PathBuf>,
    /// Control/UDP reconnect thresholds and retry policy (6a).
    pub reconnect: ReconnectPolicy,
    /// 7a P1: opt-in fixed Opus in-band FEC (default off until P6).
    pub fec: FecConfig,
}

impl Default for CallConfig {
    fn default() -> Self {
        Self {
            recv_queue_frames: DEFAULT_RECV_QUEUE_FRAMES,
            mixer: MixerConfig::default(),
            vad: VadConfig::default(),
            ptt_mode: false,
            ptt_release_delay_ms: DEFAULT_PTT_RELEASE_DELAY_MS,
            device_stall_timeout: DEFAULT_DEVICE_STALL_TIMEOUT,
            device_stall_grace: DEFAULT_DEVICE_STALL_GRACE,
            dump_sent: None,
            dump_mix: None,
            dump_arrivals: None,
            reconnect: ReconnectPolicy::default(),
            fec: FecConfig::default(),
        }
    }
}

/// Receive-side, one-way latency estimate built from the six required terms
/// plus the two measured resampler delays. All values are milliseconds.
///
/// `network_one_way_ms` is **local RTT / 2**, i.e. "本端到服务器 RTT/2"; the
/// server echoes PING/PONG, so this is not a direct peer-to-peer one-way
/// measurement and is biased when the server is co-located with either end
/// (that end's RTT is ~0).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LatencyEstimate {
    pub capture_frame_ms: f32,
    pub capture_callback_ms: f32,
    pub capture_resample_ms: f32,
    pub network_one_way_ms: f32,
    pub jitter_target_ms: u32,
    pub playback_ring_ms: f32,
    pub output_callback_ms: f32,
    pub output_resample_ms: f32,
    pub total_ms: f32,
}

fn callback_ms(frames: u32, sample_rate: u32) -> f32 {
    if sample_rate == 0 {
        0.0
    } else {
        frames as f32 * 1000.0 / sample_rate as f32
    }
}

/// Pure latency arithmetic. Returns `None` until both a remote speaker
/// (jitter target) and a **fresh** RTT sample exist. The network term uses the
/// median of the last five RTT samples; samples older than `RTT_STALE_MS` are
/// rejected instead of reusing a stale value forever.
#[allow(clippy::too_many_arguments)]
fn estimate_latency(
    rtt: Option<&RttStats>,
    jitter_target_ms: Option<u32>,
    ring_level_frames: f32,
    input_callback_frames_last: u32,
    input_sample_rate: u32,
    input_resampler_delay_frames: u32,
    output_callback_frames_last: u32,
    output_sample_rate: u32,
    output_resampler_delay_frames: u32,
) -> Option<LatencyEstimate> {
    let rtt = rtt.filter(|rtt| rtt.is_fresh())?;
    let jitter_target_ms = jitter_target_ms?;
    let capture_frame_ms = 20.0_f32;
    let capture_callback_ms = callback_ms(input_callback_frames_last, input_sample_rate);
    let capture_resample_ms = input_resampler_delay_frames as f32 / 48.0;
    let network_one_way_ms = rtt.median_ms as f32 / 2.0;
    let playback_ring_ms = ring_level_frames.max(0.0) * 20.0;
    let output_callback_ms = callback_ms(output_callback_frames_last, output_sample_rate);
    let output_resample_ms = output_resampler_delay_frames as f32 / 48.0;
    let total_ms = capture_frame_ms
        + capture_callback_ms
        + capture_resample_ms
        + network_one_way_ms
        + jitter_target_ms as f32
        + playback_ring_ms
        + output_callback_ms
        + output_resample_ms;
    Some(LatencyEstimate {
        capture_frame_ms,
        capture_callback_ms,
        capture_resample_ms,
        network_one_way_ms,
        jitter_target_ms,
        playback_ring_ms,
        output_callback_ms,
        output_resample_ms,
        total_ms,
    })
}

/// Snapshot returned by [`VoiceCall::stats`].
#[derive(Clone, Debug, Default)]
pub struct CallStats {
    pub phase: CallPhase,
    pub muted: bool,
    pub deafened: bool,
    pub sent_frames: u64,
    pub send_errors: u64,
    pub muted_skipped_frames: u64,
    pub capture_frames: u64,
    pub encode_errors: u64,
    /// Latest completed 1 s window of encoded Opus payload bytes / second
    /// (includes FEC/LBRR; excludes UDP/Noise headers). 0 until the first window.
    pub encoded_payload_bps: u64,
    pub recv_frames: u64,
    pub recv_queue_dropped: u64,
    pub recv_errors: u64,
    /// Age of the newest authenticated downlink packet/PONG while Live.
    pub downlink_silence_ms: u64,
    /// Progress while `phase == Reconnecting`; None otherwise.
    pub reconnect: Option<ReconnectStatus>,
    pub reconnect_attempts: u64,
    pub reconnect_successes: u64,
    pub reconnect_giveups: u64,
    pub reconnect_total_ms: u64,
    /// Successful UDP/Noise session rebuilds (media-only or after control loss).
    pub media_rehandshakes: u64,
    /// Captured frames counted while the call was Reconnecting.
    pub reconnect_skipped_frames: u64,
    pub jitter_target_delay_ms: Option<u32>,
    pub jitter_buffered_packets: usize,
    pub jitter_buffered_packets_max: usize,
    /// Current maximum buffered packets over a single speaker (high-water
    /// events use this per-speaker value).
    pub jitter_buffered_packets_max_speaker: usize,
    pub deafened_output_frames: u64,
    pub mixer_totals: MixerTotals,
    pub mixer_stats: MixerStats,
    pub underruns: u64,
    pub capture_dropped_frames: u64,
    /// Total stream errors, then the cpal `ErrorKind` breakdown.
    pub stream_errors: u64,
    pub stream_errors_xrun: u64,
    pub stream_errors_device_changed: u64,
    pub stream_errors_other: u64,
    pub ring_level_frames: f32,
    pub ring_level_min_frames: f32,
    pub ring_level_max_frames: f32,
    pub vad_suppressed_frames: u64,
    pub ptt_released_frames: u64,
    pub pre_roll_flushed_frames: u64,
    /// RMS of the most recent captured input frame, in i16 units (for tuning
    /// `--vad-threshold`).
    pub current_input_rms: u16,
    /// Maximum per-frame input RMS over the last 1 second (last 50 frames).
    pub max_input_rms_1s: u16,
    pub input_callbacks: u64,
    pub output_callbacks: u64,
    /// Completed PING/PONG RTT samples (None until the first PONG).
    pub rtt: Option<RttStats>,
    /// Per-second receive-side latency estimate; None until a remote speaker
    /// and an RTT sample exist.
    pub latency: Option<LatencyEstimate>,
    /// Counts of emitted jitter-buffer event lines.
    pub jitter_high_events: u64,
    pub jitter_burst_events: u64,
    pub ptt_mode: bool,
    pub ptt_pressed: bool,
    /// WAV frames written by `--dump-sent` (zero padding excluded).
    pub dump_sent_frames: u64,
    /// Frames dropped because the dump-sent queue was full.
    pub dump_sent_dropped: u64,
    /// WAV frames written by `--dump-mix` (zero padding excluded).
    pub dump_mix_frames: u64,
    /// Frames dropped because the dump-mix queue was full.
    pub dump_mix_dropped: u64,
    /// Writer-side errors from either WAV dump (I/O, bad frame index, …).
    pub dump_errors: u64,
    /// Rows written by `--dump-arrivals` (zero padding does not exist here).
    pub dump_arrivals_frames: u64,
    /// Rows dropped because the arrival-dump queue was full/disconnected.
    pub dump_arrivals_dropped: u64,
    /// Writer-side errors from `--dump-arrivals`.
    pub dump_arrivals_errors: u64,
    pub last_error: Option<String>,
}

// ---------------------------------------------------------------------------
// Shared state + VoiceCall handle
// ---------------------------------------------------------------------------

struct CallShared {
    state: CallState,
    stop_tx: watch::Sender<bool>,
    last_error: Mutex<Option<String>>,
    sent_frames: AtomicU64,
    send_errors: AtomicU64,
    muted_skipped_frames: AtomicU64,
    capture_frames: AtomicU64,
    encode_errors: AtomicU64,
    encoded_payload_bps: AtomicU64,
    recv_frames: AtomicU64,
    recv_queue_dropped: AtomicU64,
    recv_errors: AtomicU64,
    /// Incremented by receive/send tasks on a real UDP IO fault.
    media_faults: AtomicU64,
    downlink_silence_ms: AtomicU64,
    /// Incremented when the playback pump must discard old-session audio.
    media_reset_seq: AtomicU64,
    reconnect: Mutex<Option<ReconnectStatus>>,
    reconnect_attempts: AtomicU64,
    reconnect_successes: AtomicU64,
    reconnect_giveups: AtomicU64,
    reconnect_total_ms: AtomicU64,
    media_rehandshakes: AtomicU64,
    reconnect_skipped_frames: AtomicU64,
    vad_suppressed_frames: AtomicU64,
    ptt_released_frames: AtomicU64,
    pre_roll_flushed_frames: AtomicU64,
    current_input_rms: AtomicU32,
    max_input_rms_1s: AtomicU32,
    dump_sent: Option<Arc<DumpCounters>>,
    dump_mix: Option<Arc<DumpCounters>>,
    dump_arrivals: Option<Arc<DumpCounters>>,
    /// Counters refreshed from `CallAudioStats` by the supervisor monitor (and
    /// therefore also current on the iteration that fails the call).
    stream_errors: AtomicU64,
    stream_errors_xrun: AtomicU64,
    stream_errors_device_changed: AtomicU64,
    stream_errors_other: AtomicU64,
    jitter_high_events: AtomicU64,
    jitter_burst_events: AtomicU64,
    rtt: Mutex<Option<Arc<RttTracker>>>,
    snapshot: Mutex<CallSnapshot>,
}

impl CallShared {
    fn new(
        config: &CallConfig,
        dump_sent: Option<Arc<DumpCounters>>,
        dump_mix: Option<Arc<DumpCounters>>,
        dump_arrivals: Option<Arc<DumpCounters>>,
    ) -> Self {
        let (stop_tx, _) = watch::channel(false);
        let _ = config;
        Self {
            state: CallState::new(),
            stop_tx,
            last_error: Mutex::new(None),
            sent_frames: AtomicU64::new(0),
            send_errors: AtomicU64::new(0),
            muted_skipped_frames: AtomicU64::new(0),
            capture_frames: AtomicU64::new(0),
            encode_errors: AtomicU64::new(0),
            encoded_payload_bps: AtomicU64::new(0),
            recv_frames: AtomicU64::new(0),
            recv_queue_dropped: AtomicU64::new(0),
            recv_errors: AtomicU64::new(0),
            media_faults: AtomicU64::new(0),
            downlink_silence_ms: AtomicU64::new(0),
            media_reset_seq: AtomicU64::new(0),
            reconnect: Mutex::new(None),
            reconnect_attempts: AtomicU64::new(0),
            reconnect_successes: AtomicU64::new(0),
            reconnect_giveups: AtomicU64::new(0),
            reconnect_total_ms: AtomicU64::new(0),
            media_rehandshakes: AtomicU64::new(0),
            reconnect_skipped_frames: AtomicU64::new(0),
            vad_suppressed_frames: AtomicU64::new(0),
            ptt_released_frames: AtomicU64::new(0),
            pre_roll_flushed_frames: AtomicU64::new(0),
            current_input_rms: AtomicU32::new(0),
            max_input_rms_1s: AtomicU32::new(0),
            dump_sent,
            dump_mix,
            dump_arrivals,
            stream_errors: AtomicU64::new(0),
            stream_errors_xrun: AtomicU64::new(0),
            stream_errors_device_changed: AtomicU64::new(0),
            stream_errors_other: AtomicU64::new(0),
            jitter_high_events: AtomicU64::new(0),
            jitter_burst_events: AtomicU64::new(0),
            rtt: Mutex::new(None),
            snapshot: Mutex::new(CallSnapshot::default()),
        }
    }

    fn set_rtt_tracker(&self, tracker: Arc<RttTracker>) {
        if let Ok(mut slot) = self.rtt.lock() {
            *slot = Some(tracker);
        }
    }

    fn clear_rtt_tracker(&self) {
        if let Ok(mut slot) = self.rtt.lock() {
            *slot = None;
        }
    }

    fn set_reconnect(&self, reconnect: Option<ReconnectStatus>) {
        if let Ok(mut slot) = self.reconnect.lock() {
            *slot = reconnect;
        }
    }

    fn reconnect_snapshot(&self) -> Option<ReconnectStatus> {
        self.reconnect.lock().ok().and_then(|guard| guard.clone())
    }

    fn rtt_snapshot(&self) -> Option<RttStats> {
        self.rtt
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().and_then(|tracker| tracker.snapshot()))
    }

    /// The RTT value used by latency/event lines: only a fresh sample's median
    /// qualifies; stale samples show as missing.
    fn rtt_report_ms(&self) -> Option<f64> {
        self.rtt_snapshot()
            .filter(|rtt| rtt.is_fresh())
            .map(|rtt| rtt.median_ms)
    }

    fn stop_receiver(&self) -> watch::Receiver<bool> {
        self.stop_tx.subscribe()
    }

    fn is_stopping(&self) -> bool {
        self.state.is_stopping()
    }

    fn set_error(&self, error: &str) {
        if let Ok(mut slot) = self.last_error.lock()
            && slot.is_none()
        {
            *slot = Some(error.to_owned());
        }
    }

    /// Mark the call Failed, record the first error and wake everything.
    fn fail(&self, error: &str) {
        self.set_error(error);
        self.state.fail();
        let _ = self.stop_tx.send_replace(true);
    }

    fn publish(&self, pump: &PlaybackPump, audio: &CallAudioStats) {
        let snapshot = pump.snapshot(audio);
        if let Ok(mut slot) = self.snapshot.lock() {
            *slot = snapshot;
        }
    }

    fn snapshot(&self) -> CallSnapshot {
        self.snapshot
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

/// Handle to a live call. Created by [`VoiceCall::start`]; dropping it stops
/// the call.
pub struct VoiceCall {
    shared: Arc<CallShared>,
    supervisor: Mutex<Option<JoinHandle<()>>>,
}

impl VoiceCall {
    /// Start a call on the voice channel the control session has already
    /// joined (the caller requests voice with `Command::Voice`; `VoiceCall`
    /// takes over from the Connection's `voice_endpoint` event).
    ///
    /// `open_audio` is invoked once, after the Noise handshake and `controls`
    /// succeeded; it returns the audio backend (real `AudioIo` on Windows,
    /// `FakeAudio` in tests).
    pub fn start<A, F>(
        connection: Arc<Connection>,
        identity: Identity,
        config: CallConfig,
        open_audio: F,
    ) -> Result<Self, String>
    where
        A: CallAudio + 'static,
        F: FnOnce() -> Result<A, String> + Send + 'static,
    {
        // Diagnostic WAV dumps: counters live in CallShared; the handles own
        // the writer threads and are finalized at teardown (or on drop).
        {
            let paths: Vec<&PathBuf> = [
                config.dump_sent.as_ref(),
                config.dump_mix.as_ref(),
                config.dump_arrivals.as_ref(),
            ]
            .into_iter()
            .flatten()
            .collect();
            for (index, first) in paths.iter().enumerate() {
                for second in &paths[index + 1..] {
                    if first == second {
                        return Err(format!(
                            "诊断 dump 文件不能指向同一个路径：{}",
                            first.display()
                        ));
                    }
                }
            }
        }
        let dump_sent_counters = config
            .dump_sent
            .as_ref()
            .map(|_| Arc::new(DumpCounters::default()));
        let dump_mix_counters = config
            .dump_mix
            .as_ref()
            .map(|_| Arc::new(DumpCounters::default()));
        let dump_arrivals_counters = config
            .dump_arrivals
            .as_ref()
            .map(|_| Arc::new(DumpCounters::default()));
        let dump_sent_handle = match (&config.dump_sent, &dump_sent_counters) {
            (Some(path), Some(counters)) => Some(DumpHandle::start_sent(path, counters.clone())?.0),
            _ => None,
        };
        let dump_mix_handle = match (&config.dump_mix, &dump_mix_counters) {
            (Some(path), Some(counters)) => Some(DumpHandle::start_mix(path, counters.clone())?.0),
            _ => None,
        };
        let dump_arrivals_handle = match (&config.dump_arrivals, &dump_arrivals_counters) {
            (Some(path), Some(counters)) => {
                Some(ArrivalDumpHandle::start(path, counters.clone())?.0)
            }
            _ => None,
        };
        let shared = Arc::new(CallShared::new(
            &config,
            dump_sent_counters,
            dump_mix_counters,
            dump_arrivals_counters,
        ));
        if config.ptt_mode {
            shared.state.set_ptt_mode(true);
        }
        let thread_shared = shared.clone();
        let supervisor = thread::Builder::new()
            .name("ycall-voice-call".into())
            .spawn(move || {
                if let Err(error) = supervise(
                    thread_shared.clone(),
                    connection,
                    identity,
                    config,
                    open_audio,
                    dump_sent_handle,
                    dump_mix_handle,
                    dump_arrivals_handle,
                ) {
                    thread_shared.fail(&error);
                }
            })
            .map_err(|error| format!("无法启动 VoiceCall 线程：{error}"))?;
        Ok(Self {
            shared,
            supervisor: Mutex::new(Some(supervisor)),
        })
    }

    pub fn phase(&self) -> CallPhase {
        self.shared.state.phase()
    }

    pub fn is_muted(&self) -> bool {
        self.shared.state.is_muted()
    }

    pub fn is_deafened(&self) -> bool {
        self.shared.state.is_deafened()
    }

    /// Mute: stop sending audio packets; the session, keepalive, receive path
    /// and playback stay untouched.
    pub fn set_muted(&self, muted: bool) {
        self.shared.state.set_muted(muted);
    }

    /// Deafen: playback writes silence frames (mixer/receive keep running).
    pub fn set_deafened(&self, deafened: bool) {
        self.shared.state.set_deafened(deafened);
    }

    /// Push-to-talk key state: true = pressed (sending allowed in PTT mode),
    /// false = released. In PTT mode sending keeps going for
    /// `CallConfig.ptt_release_delay_ms` after release (default 100 ms), then
    /// stops until pressed again.
    pub fn set_ptt(&self, pressed: bool) {
        self.shared.state.set_ptt(pressed);
    }

    /// Switch between VAD-gated sending (false, default) and push-to-talk
    /// (true). Changing the mode resets the send gate state.
    pub fn set_ptt_mode(&self, enabled: bool) {
        self.shared.state.set_ptt_mode(enabled);
    }

    pub fn is_ptt_mode(&self) -> bool {
        self.shared.state.is_ptt_mode()
    }

    pub fn is_ptt_pressed(&self) -> bool {
        self.shared.state.is_ptt_pressed()
    }

    pub fn last_error(&self) -> Option<String> {
        self.shared
            .last_error
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    pub fn stats(&self) -> CallStats {
        let snapshot = self.shared.snapshot();
        let shared = &self.shared;
        let rtt = shared.rtt_snapshot();
        let latency = estimate_latency(
            rtt.as_ref(),
            snapshot.jitter_target_delay_ms,
            snapshot.ring_level_frames,
            snapshot.input_callback_frames_last,
            snapshot.input_sample_rate,
            snapshot.input_resampler_delay_frames,
            snapshot.output_callback_frames_last,
            snapshot.output_sample_rate,
            snapshot.output_resampler_delay_frames,
        );
        CallStats {
            phase: shared.state.phase(),
            muted: shared.state.is_muted(),
            deafened: shared.state.is_deafened(),
            sent_frames: shared.sent_frames.load(Ordering::Relaxed),
            send_errors: shared.send_errors.load(Ordering::Relaxed),
            muted_skipped_frames: shared.muted_skipped_frames.load(Ordering::Relaxed),
            capture_frames: shared.capture_frames.load(Ordering::Relaxed),
            encode_errors: shared.encode_errors.load(Ordering::Relaxed),
            encoded_payload_bps: shared.encoded_payload_bps.load(Ordering::Relaxed),
            recv_frames: shared.recv_frames.load(Ordering::Relaxed),
            recv_queue_dropped: shared.recv_queue_dropped.load(Ordering::Relaxed),
            recv_errors: shared.recv_errors.load(Ordering::Relaxed),
            downlink_silence_ms: shared.downlink_silence_ms.load(Ordering::Relaxed),
            reconnect: shared.reconnect_snapshot(),
            reconnect_attempts: shared.reconnect_attempts.load(Ordering::Relaxed),
            reconnect_successes: shared.reconnect_successes.load(Ordering::Relaxed),
            reconnect_giveups: shared.reconnect_giveups.load(Ordering::Relaxed),
            reconnect_total_ms: shared.reconnect_total_ms.load(Ordering::Relaxed),
            media_rehandshakes: shared.media_rehandshakes.load(Ordering::Relaxed),
            reconnect_skipped_frames: shared.reconnect_skipped_frames.load(Ordering::Relaxed),
            jitter_target_delay_ms: snapshot.jitter_target_delay_ms,
            jitter_buffered_packets: snapshot.jitter_buffered_packets,
            jitter_buffered_packets_max: snapshot.jitter_buffered_packets_max,
            jitter_buffered_packets_max_speaker: snapshot.jitter_buffered_packets_max_speaker,
            deafened_output_frames: snapshot.deafened_output_frames,
            mixer_totals: snapshot.mixer_totals,
            mixer_stats: snapshot.mixer_stats,
            underruns: snapshot.underruns,
            capture_dropped_frames: snapshot.capture_dropped_frames,
            stream_errors: shared.stream_errors.load(Ordering::Relaxed),
            stream_errors_xrun: shared.stream_errors_xrun.load(Ordering::Relaxed),
            stream_errors_device_changed: shared
                .stream_errors_device_changed
                .load(Ordering::Relaxed),
            stream_errors_other: shared.stream_errors_other.load(Ordering::Relaxed),
            ring_level_frames: snapshot.ring_level_frames,
            ring_level_min_frames: snapshot.ring_level_min_frames,
            ring_level_max_frames: snapshot.ring_level_max_frames,
            vad_suppressed_frames: shared.vad_suppressed_frames.load(Ordering::Relaxed),
            ptt_released_frames: shared.ptt_released_frames.load(Ordering::Relaxed),
            pre_roll_flushed_frames: shared.pre_roll_flushed_frames.load(Ordering::Relaxed),
            current_input_rms: shared.current_input_rms.load(Ordering::Relaxed) as u16,
            max_input_rms_1s: shared.max_input_rms_1s.load(Ordering::Relaxed) as u16,
            input_callbacks: snapshot.input_callbacks,
            output_callbacks: snapshot.output_callbacks,
            rtt,
            latency,
            jitter_high_events: shared.jitter_high_events.load(Ordering::Relaxed),
            jitter_burst_events: shared.jitter_burst_events.load(Ordering::Relaxed),
            ptt_mode: shared.state.is_ptt_mode(),
            ptt_pressed: shared.state.is_ptt_pressed(),
            dump_sent_frames: shared
                .dump_sent
                .as_ref()
                .map_or(0, |c| c.frames.load(Ordering::Relaxed)),
            dump_sent_dropped: shared
                .dump_sent
                .as_ref()
                .map_or(0, |c| c.dropped.load(Ordering::Relaxed)),
            dump_mix_frames: shared
                .dump_mix
                .as_ref()
                .map_or(0, |c| c.frames.load(Ordering::Relaxed)),
            dump_mix_dropped: shared
                .dump_mix
                .as_ref()
                .map_or(0, |c| c.dropped.load(Ordering::Relaxed)),
            dump_errors: shared
                .dump_sent
                .as_ref()
                .map_or(0, |c| c.errors.load(Ordering::Relaxed))
                + shared
                    .dump_mix
                    .as_ref()
                    .map_or(0, |c| c.errors.load(Ordering::Relaxed))
                + shared
                    .dump_arrivals
                    .as_ref()
                    .map_or(0, |c| c.errors.load(Ordering::Relaxed)),
            dump_arrivals_frames: shared
                .dump_arrivals
                .as_ref()
                .map_or(0, |c| c.frames.load(Ordering::Relaxed)),
            dump_arrivals_dropped: shared
                .dump_arrivals
                .as_ref()
                .map_or(0, |c| c.dropped.load(Ordering::Relaxed)),
            dump_arrivals_errors: shared
                .dump_arrivals
                .as_ref()
                .map_or(0, |c| c.errors.load(Ordering::Relaxed)),
            last_error: self.last_error(),
        }
    }

    /// Block until the call is Live, or return the failure reason / timeout.
    pub fn wait_live(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.phase() {
                CallPhase::Live => return Ok(()),
                CallPhase::Failed | CallPhase::Stopped => {
                    return Err(self.last_error().unwrap_or_else(|| {
                        format!("通话未就绪就已结束（{}）", self.phase().name())
                    }));
                }
                other => {
                    if Instant::now() >= deadline {
                        return Err(format!("等待通话就绪超时（当前 {}）", other.name()));
                    }
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Stop the call (idempotent): signals the supervisor, which stops the
    /// ticker, closes the audio device and drops the voice session. Sends
    /// `controls {send:false, receive:false}` best-effort first.
    pub fn stop(&self) {
        self.shared.state.stop();
        let _ = self.shared.stop_tx.send_replace(true);
        let handle = self
            .supervisor
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

impl Drop for VoiceCall {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// Supervisor thread: endpoint → handshake → controls → audio/threads → monitor
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn supervise<A, F>(
    shared: Arc<CallShared>,
    connection: Arc<Connection>,
    identity: Identity,
    config: CallConfig,
    open_audio: F,
    dump_sent: Option<DumpHandle>,
    dump_mix: Option<DumpHandle>,
    dump_arrivals: Option<ArrivalDumpHandle>,
) -> Result<(), String>
where
    A: CallAudio + 'static,
    F: FnOnce() -> Result<A, String> + Send + 'static,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("无法创建语音运行时：{error}"))?;
    runtime.block_on(supervise_async(
        shared,
        connection,
        identity,
        config,
        open_audio,
        dump_sent,
        dump_mix,
        dump_arrivals,
    ))
}

async fn wait_for_stop(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

fn slots_from_snapshot(snapshot: &ycall_core::Snapshot) -> Vec<u8> {
    snapshot
        .members
        .iter()
        .filter_map(|member| u8::try_from(member.slot).ok())
        .collect()
}

fn format_stream_error_event(
    error: &CallStreamError,
    stats: &CallAudioStats,
    rtt_last_ms: Option<f64>,
    live_elapsed_ms: u64,
) -> String {
    let stamp = format_unix_ms_utc(error.wall_unix_ms);
    let detail = match &error.message {
        Some(message) if !message.is_empty() => format!("：{message}"),
        _ => String::new(),
    };
    let rtt = match rtt_last_ms {
        Some(ms) => format!("{ms:.1} ms"),
        None => "—".to_string(),
    };
    format!(
        "[{stamp}] stream_error: {}流 {}（elapsed {} ms）{} — 累计 Xrun={} / DeviceChanged={} / 其他={}；最近 RTT {rtt}（Live+{:.1}s）",
        error.stream,
        error.kind,
        error.elapsed_ms,
        detail,
        stats.stream_errors_xrun,
        stats.stream_errors_device_changed,
        stats.stream_errors_other,
        live_elapsed_ms as f64 / 1000.0,
    )
}

fn emit_jitter_event(shared: &CallShared, event: &JitterEvent) {
    match event.kind {
        JitterEventKind::HighWater => {
            shared.jitter_high_events.fetch_add(1, Ordering::Relaxed);
        }
        JitterEventKind::Burst => {
            shared.jitter_burst_events.fetch_add(1, Ordering::Relaxed);
        }
    }
    let rtt_last_ms = shared.rtt_report_ms();
    println!("{}", format_jitter_event(event, rtt_last_ms));
}

enum LiveExit {
    Stop,
    ControlLost(String),
    MediaLost(String),
    Terminal(String),
}

struct MediaTasks {
    recv: tokio::task::JoinHandle<()>,
    probe: tokio::task::JoinHandle<()>,
}

impl MediaTasks {
    fn spawn(
        shared: &Arc<CallShared>,
        session: &Arc<VoiceSession>,
        frame_tx: SyncSender<(AudioFrame, Instant)>,
        dump_arrivals: Option<ArrivalSink>,
    ) -> Self {
        let recv_shared = shared.clone();
        let recv_session = session.clone();
        let mut recv_stop = shared.stop_receiver();
        let recv = tokio::spawn(async move {
            let mut arrival_origin: Option<Instant> = None;
            loop {
                tokio::select! {
                    _ = wait_for_stop(&mut recv_stop) => break,
                    result = recv_session.recv() => match result {
                        Ok(frame) => {
                            let arrival = Instant::now();
                            recv_shared.recv_frames.fetch_add(1, Ordering::Relaxed);
                            if let Some(sink) = &dump_arrivals {
                                let origin = *arrival_origin.get_or_insert(arrival);
                                sink.arrival(
                                    arrival.saturating_duration_since(origin).as_micros() as u64,
                                    &frame,
                                );
                            }
                            if frame_tx.try_send((frame, arrival)).is_err() {
                                recv_shared.recv_queue_dropped.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(_) => {
                            recv_shared.recv_errors.fetch_add(1, Ordering::Relaxed);
                            recv_shared.media_faults.fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                    }
                }
            }
        });
        let probe_session = session.clone();
        let mut probe_stop = shared.stop_receiver();
        let probe = tokio::spawn(async move {
            let mut interval = tokio::time::interval(RTT_PROBE_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = wait_for_stop(&mut probe_stop) => break,
                    _ = interval.tick() => {
                        let _ = probe_session.send_rtt_probe().await;
                    }
                }
            }
        });
        Self { recv, probe }
    }

    async fn stop(self) {
        self.recv.abort();
        self.probe.abort();
        let _ = self.recv.await;
        let _ = self.probe.await;
    }
}

fn spawn_send_task(
    shared: Arc<CallShared>,
    audio: Arc<dyn CallAudio>,
    send_slot: Arc<Mutex<Option<Arc<VoiceSession>>>>,
    dump_sent: Option<DumpSink>,
    vad_config: VadConfig,
    ptt_release_delay_ms: u32,
    fec: FecConfig,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut encoder = match VoiceEncoder::new() {
            Ok(encoder) => encoder,
            Err(error) => {
                shared.fail(&format!("无法创建 Opus 编码器：{error}"));
                return;
            }
        };
        if let Err(error) = encoder.apply_fec(&fec) {
            shared.fail(&format!("无法配置 Opus FEC：{error}"));
            return;
        }
        let mut fec_budget = FecBudget::new(fec.max_avg_bitrate_bps);
        let mut fec_fallback = false;
        let mut scheduler = SendScheduler::new(vad_config.pre_roll_frames);
        let mut vad = VadGate::new(vad_config);
        let mut ptt = PttGate::new(ptt_release_delay_ms);
        let mut rms_meter = RmsMeter::new();
        let mut last_ptt_mode = shared.state.is_ptt_mode();
        loop {
            if shared.is_stopping() {
                break;
            }
            if let Some(frame) = audio.try_recv_capture() {
                shared.capture_frames.fetch_add(1, Ordering::Relaxed);
                let rms = frame_rms(&frame);
                let max_rms_1s = rms_meter.push(rms);
                shared
                    .current_input_rms
                    .store(u32::from(rms), Ordering::Relaxed);
                shared
                    .max_input_rms_1s
                    .store(u32::from(max_rms_1s), Ordering::Relaxed);

                let ptt_mode = shared.state.is_ptt_mode();
                if ptt_mode != last_ptt_mode {
                    vad.reset();
                    ptt.reset();
                    last_ptt_mode = ptt_mode;
                }
                let content_gate = if ptt_mode {
                    ptt.update(shared.state.is_ptt_pressed())
                } else {
                    vad.update(rms)
                };
                let allowed = shared.state.audio_send_enabled();
                let emit = send_allowed(&shared.state, content_gate);
                let (frames, pre_roll_flushed) = scheduler.push(frame, emit);
                if shared.state.phase() == CallPhase::Reconnecting {
                    scheduler.discard_for_reconnect();
                }
                if pre_roll_flushed > 0 {
                    shared
                        .pre_roll_flushed_frames
                        .fetch_add(pre_roll_flushed as u64, Ordering::Relaxed);
                }
                if !allowed {
                    if shared.state.phase() == CallPhase::Reconnecting {
                        shared
                            .reconnect_skipped_frames
                            .fetch_add(1, Ordering::Relaxed);
                    } else {
                        shared.muted_skipped_frames.fetch_add(1, Ordering::Relaxed);
                    }
                } else if !content_gate {
                    if ptt_mode {
                        shared.ptt_released_frames.fetch_add(1, Ordering::Relaxed);
                    } else {
                        shared.vad_suppressed_frames.fetch_add(1, Ordering::Relaxed);
                    }
                }
                for outgoing in frames {
                    if let Some(sink) = &dump_sent {
                        sink.sent(outgoing.index, &outgoing.pcm);
                    }
                    match encoder.encode(&outgoing.pcm) {
                        Ok(packet) => {
                            let budget_exceeded =
                                fec_budget.observe_at(packet.len(), std::time::Instant::now());
                            shared
                                .encoded_payload_bps
                                .store(u64::from(fec_budget.last_bps()), Ordering::Relaxed);
                            if fec.enabled && !fec_fallback && budget_exceeded {
                                fec_fallback = true;
                                let off = FecConfig {
                                    enabled: false,
                                    ..fec.clone()
                                };
                                if let Err(error) = encoder.apply_fec(&off) {
                                    shared.fail(&format!("无法回退 Opus FEC：{error}"));
                                    return;
                                }
                                println!(
                                    "[{}] fec_budget_fallback: FEC 平均码率 {} bps 超过上限 {} bps，本通话回退 FEC off / {:.0} kbps",
                                    format_unix_ms_utc(now_unix_ms()),
                                    fec_budget.last_bps(),
                                    fec.max_avg_bitrate_bps,
                                    DEFAULT_BITRATE as f64 / 1000.0,
                                );
                            }
                            let session = send_slot
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .clone();
                            match session {
                                Some(session) => {
                                    match session
                                        .send_audio(outgoing.seq, outgoing.ts, &packet)
                                        .await
                                    {
                                        Ok(()) => {
                                            shared.sent_frames.fetch_add(1, Ordering::Relaxed);
                                        }
                                        Err(_) => {
                                            shared.send_errors.fetch_add(1, Ordering::Relaxed);
                                            shared.media_faults.fetch_add(1, Ordering::Relaxed);
                                        }
                                    }
                                }
                                None => {
                                    shared
                                        .reconnect_skipped_frames
                                        .fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        Err(_) => {
                            shared.encode_errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            } else {
                tokio::time::sleep(CAPTURE_POLL).await;
            }
        }
    })
}

fn poll_control(
    connection: &Connection,
    last_revision: &mut u64,
    last_status: &mut Status,
    latest_slots: &mut Vec<u8>,
) -> bool {
    let Some(status) = connection.status_since(*last_revision) else {
        return false;
    };
    *last_revision = status.revision;
    if let Some(snapshot) = &status.snapshot {
        *latest_slots = slots_from_snapshot(snapshot);
    }
    *last_status = status;
    true
}

fn print_reconnect_start(reason: &str, policy: &ReconnectPolicy) {
    println!(
        "[{}] reconnect_start: 连接中断（{reason}）；开始自动重连（总预算 {:.0} s）",
        format_unix_ms_utc(now_unix_ms()),
        policy.total_timeout_ms as f64 / 1000.0,
    );
}

fn print_reconnect_ok(attempt: u32, elapsed: Duration) {
    println!(
        "[{}] reconnect_ok: 通话已恢复（第 {attempt} 次，中断 {:.1} s）",
        format_unix_ms_utc(now_unix_ms()),
        elapsed.as_secs_f64(),
    );
}

fn print_reconnect_giveup(attempt: u32, elapsed: Duration, reason: &str) {
    println!(
        "[{}] reconnect_giveup: 重连放弃（已 {:.1} s，共 {attempt} 次）：{reason}",
        format_unix_ms_utc(now_unix_ms()),
        elapsed.as_secs_f64(),
    );
}

#[allow(clippy::too_many_arguments)]
async fn supervise_async<A, F>(
    shared: Arc<CallShared>,
    connection: Arc<Connection>,
    identity: Identity,
    config: CallConfig,
    open_audio: F,
    dump_sent_handle: Option<DumpHandle>,
    dump_mix_handle: Option<DumpHandle>,
    dump_arrivals_handle: Option<ArrivalDumpHandle>,
) -> Result<(), String>
where
    A: CallAudio + 'static,
    F: FnOnce() -> Result<A, String> + Send + 'static,
{
    let dump_sent_sink = dump_sent_handle.as_ref().map(DumpHandle::sink);
    let dump_mix_sink = dump_mix_handle.as_ref().map(DumpHandle::sink);
    let dump_arrivals_sink = dump_arrivals_handle.as_ref().map(ArrivalDumpHandle::sink);
    if !shared.state.begin() {
        return Err(format!(
            "VoiceCall 状态异常：无法从 {} 开始",
            shared.state.phase().name()
        ));
    }
    let policy = config.reconnect;
    if let Err(error) = policy.validate() {
        return Err(format!("重连参数无效：{error}"));
    }
    let mut stop_rx = shared.stop_receiver();
    let mut last_revision = 0u64;
    let (slot_tx, slot_rx) = sync_channel::<Vec<u8>>(SLOT_QUEUE_FRAMES);
    let mut latest_slots: Vec<u8> = Vec::new();
    let mut slots_unsent = false;
    let mut last_status = Status::default();
    let mut control_generation = 0u64;
    let _ = poll_control(
        &connection,
        &mut last_revision,
        &mut last_status,
        &mut latest_slots,
    );

    // ---- 1. Wait for the first Connection VoiceEndpoint. -------------------
    let mut endpoint = None;
    let mut server_id = String::new();
    while endpoint.is_none() {
        if shared.is_stopping() {
            return Ok(());
        }
        let _ = poll_control(
            &connection,
            &mut last_revision,
            &mut last_status,
            &mut latest_slots,
        );
        control_generation = last_status.generation;
        if last_status.phase == "disconnected" {
            return Err(format!("控制连接已断开：{}", last_status.message));
        }
        if let Some(remote) = &last_status.voice_endpoint {
            server_id = last_status.server_id.clone();
            endpoint = Some(remote.clone());
        }
        if endpoint.is_none() {
            tokio::select! {
                _ = wait_for_stop(&mut stop_rx) => return Ok(()),
                _ = tokio::time::sleep(CONNECTION_POLL) => {}
            }
        }
    }
    let endpoint = endpoint.expect("endpoint set above");
    let mut current_endpoint = endpoint.clone();
    if !shared.state.endpoint_received() {
        return Err(format!(
            "VoiceCall 状态异常：收到语音端点时处于 {}",
            shared.state.phase().name()
        ));
    }

    // ---- 2. Initial Noise handshake. ---------------------------------------
    let session = tokio::select! {
        _ = wait_for_stop(&mut stop_rx) => return Ok(()),
        result = VoiceSession::connect(&endpoint, &identity, &server_id) => {
            result.map_err(|error| format!("语音握手失败：{error}"))?
        }
    };
    let session = Arc::new(session);
    shared.set_rtt_tracker(session.rtt_tracker());

    // ---- 3. Controls: open send & receive on the server. ------------------
    connection
        .send(Command::Controls {
            request: "call-controls".into(),
            send: true,
            receive: true,
        })
        .map_err(|error| format!("发送 controls（打开收发）失败：{error}"))?;

    // ---- 4. Open audio after controls succeeded. --------------------------
    let audio: Arc<dyn CallAudio> =
        Arc::new(open_audio().map_err(|error| format!("打开音频设备失败：{error}"))?);
    let vad_config = config.vad;
    let ptt_release_delay_ms = config.ptt_release_delay_ms;
    let device_stall_timeout = config.device_stall_timeout;
    let device_stall_grace = config.device_stall_grace;
    let ticker_mixer_config = config.mixer.clone();
    let (frame_tx, frame_rx) =
        sync_channel::<(AudioFrame, Instant)>(config.recv_queue_frames.max(1));
    let mut pump = PlaybackPump::new(config.mixer.clone(), frame_rx, slot_rx);
    let _ = slot_tx.try_send(latest_slots.clone());

    // ---- 5. Persistent playback ticker (owns the Mixer). ------------------
    let ticker_shared = shared.clone();
    let ticker_audio = audio.clone();
    let mut dump_mix_tick: u64 = 0;
    let mut ticker_reset_seq: u64 = 0;
    let ticker = audio
        .spawn_ticker(Box::new(move || {
            if ticker_shared.is_stopping() {
                return None;
            }
            let reset_seq = ticker_shared.media_reset_seq.load(Ordering::Acquire);
            if reset_seq != ticker_reset_seq {
                pump.reset(ticker_mixer_config.clone());
                ticker_reset_seq = reset_seq;
            }
            let deafened = ticker_shared.state.is_deafened();
            let reconnecting = ticker_shared.state.phase() == CallPhase::Reconnecting;
            let frame = if reconnecting {
                [0i16; FRAME_SAMPLES]
            } else {
                pump.tick(Instant::now(), deafened)
            };
            if let Some(sink) = &dump_mix_sink {
                sink.mix(dump_mix_tick, &frame);
            }
            dump_mix_tick = dump_mix_tick.wrapping_add(1);
            let audio_stats = ticker_audio.stats();
            ticker_shared.publish(&pump, &audio_stats);
            Some(frame)
        }))
        .map_err(|error| format!("无法启动播放定时线程：{error}"))?;

    if !shared.state.session_ready() {
        return Err(format!(
            "VoiceCall 状态异常：无法进入 Live（当前 {}）",
            shared.state.phase().name()
        ));
    }

    // ---- 6. Persistent send task (preserves encoder + seq/ts across
    // reconnect) and swappable session slot. --------------------------------
    let send_slot: Arc<Mutex<Option<Arc<VoiceSession>>>> =
        Arc::new(Mutex::new(Some(session.clone())));
    let send_task = spawn_send_task(
        shared.clone(),
        audio.clone(),
        send_slot.clone(),
        dump_sent_sink.clone(),
        vad_config,
        ptt_release_delay_ms,
        config.fec.clone(),
    );

    let mut media = Some(MediaTasks::spawn(
        &shared,
        &session,
        frame_tx.clone(),
        dump_arrivals_sink.clone(),
    ));
    let mut live_session = Some(session.clone());
    drop(session);
    let mut live_since = Instant::now();
    let mut media_live_since = Instant::now();
    let mut last_stream_error_count = 0usize;
    let mut last_stream_error_dropped = 0u32;
    let mut jitter_events = JitterEventDetector::new(JitterEventConfig::default());
    let initial_audio_stats = audio.stats();
    let mut last_input_callbacks = initial_audio_stats.input_callbacks;
    let mut last_output_callbacks = initial_audio_stats.output_callbacks;
    let mut last_input_change = live_since;
    let mut last_output_change = live_since;
    let mut last_media_faults = shared.media_faults.load(Ordering::Relaxed);

    let outcome: Result<(), String> = 'call: loop {
        let exit = loop {
            tokio::select! {
                _ = wait_for_stop(&mut stop_rx) => break LiveExit::Stop,
                _ = tokio::time::sleep(CONNECTION_POLL) => {
                    let now = Instant::now();
                    let audio_stats = audio.stats();
                    shared.stream_errors.store(audio_stats.stream_errors, Ordering::Relaxed);
                    shared.stream_errors_xrun.store(audio_stats.stream_errors_xrun, Ordering::Relaxed);
                    shared.stream_errors_device_changed.store(audio_stats.stream_errors_device_changed, Ordering::Relaxed);
                    shared.stream_errors_other.store(audio_stats.stream_errors_other, Ordering::Relaxed);
                    let live_elapsed_ms = now.saturating_duration_since(live_since).as_millis() as u64;
                    let rtt_last_ms = shared.rtt_report_ms();

                    let stream_errors = audio.stream_error_events();
                    if stream_errors.len() > last_stream_error_count {
                        let mut fatal = None;
                        for error in &stream_errors[last_stream_error_count..] {
                            println!(
                                "{}",
                                format_stream_error_event(
                                    error,
                                    &audio_stats,
                                    rtt_last_ms,
                                    live_elapsed_ms
                                )
                            );
                            if is_fatal_stream_error(error.kind) && fatal.is_none() {
                                let detail = match &error.message {
                                    Some(message) if !message.is_empty() => format!("：{message}"),
                                    _ => String::new(),
                                };
                                fatal = Some(format!(
                                    "音频流出错：{}流 {}{}",
                                    error.stream, error.kind, detail
                                ));
                            }
                        }
                        last_stream_error_count = stream_errors.len();
                        if let Some(reason) = fatal {
                            break LiveExit::Terminal(reason);
                        }
                    }
                    if audio_stats.stream_error_events_dropped > last_stream_error_dropped {
                        let added = audio_stats.stream_error_events_dropped - last_stream_error_dropped;
                        last_stream_error_dropped = audio_stats.stream_error_events_dropped;
                        println!(
                            "[{}] stream_error: 事件日志溢出 {} 条（按种类计数仍完整）",
                            format_unix_ms_utc(now_unix_ms()),
                            added
                        );
                    }

                    let snapshot = shared.snapshot();
                    let jitter_sample = JitterSample {
                        now,
                        wall_unix_ms: now_unix_ms(),
                        live_elapsed_ms,
                        buffered: snapshot.jitter_buffered_packets_max_speaker,
                        late: snapshot.mixer_totals.late,
                        overflow: snapshot.mixer_totals.overflow_dropped,
                    };
                    for event in jitter_events.observe(&jitter_sample) {
                        emit_jitter_event(&shared, &event);
                    }

                    if audio_stats.input_callbacks != last_input_callbacks {
                        last_input_callbacks = audio_stats.input_callbacks;
                        last_input_change = now;
                    }
                    if audio_stats.output_callbacks != last_output_callbacks {
                        last_output_callbacks = audio_stats.output_callbacks;
                        last_output_change = now;
                    }
                    if now.saturating_duration_since(live_since) >= device_stall_grace {
                        if now.saturating_duration_since(last_output_change) > device_stall_timeout {
                            break LiveExit::Terminal(format!(
                                "音频流出错：输出流 {:.1} 秒没有回调（设备可能已拔出）",
                                device_stall_timeout.as_secs_f32()
                            ));
                        }
                        if now.saturating_duration_since(last_input_change) > device_stall_timeout {
                            break LiveExit::Terminal(format!(
                                "音频流出错：输入流 {:.1} 秒没有回调（设备可能已拔出）",
                                device_stall_timeout.as_secs_f32()
                            ));
                        }
                    }

                    let faults = shared.media_faults.load(Ordering::Relaxed);
                    if faults != last_media_faults {
                        break LiveExit::MediaLost("语音 UDP IO 错误".into());
                    }

                    let changed = poll_control(
                        &connection,
                        &mut last_revision,
                        &mut last_status,
                        &mut latest_slots,
                    );
                    if changed {
                        match last_status.phase.as_str() {
                            "disconnected" => {
                                break LiveExit::Terminal(format!(
                                    "控制连接已断开：{}",
                                    last_status.message
                                ));
                            }
                            "reconnecting" => {
                                let reason = last_status
                                    .reconnect
                                    .as_ref()
                                    .map(|info| info.reason.clone())
                                    .filter(|reason| !reason.is_empty())
                                    .unwrap_or_else(|| "控制连接中断".into());
                                break LiveExit::ControlLost(reason);
                            }
                            "connected" => {
                                if last_status.generation != control_generation {
                                    break LiveExit::ControlLost("控制连接已重建".into());
                                }
                                if last_status.voice_endpoint.is_none() {
                                    break LiveExit::Terminal(
                                        "语音端点已失效（服务器移除了语音会话）".into(),
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                    if changed || slots_unsent {
                        match slot_tx.try_send(latest_slots.clone()) {
                            Ok(()) => slots_unsent = false,
                            Err(_) => slots_unsent = true,
                        }
                    }

                    let age_ms = live_session
                        .as_ref()
                        .and_then(|session| session.downlink_age_ms())
                        .unwrap_or_else(|| media_live_since.elapsed().as_millis() as u64);
                    shared
                        .downlink_silence_ms
                        .store(age_ms, Ordering::Relaxed);
                    if age_ms >= policy.media_timeout_ms {
                        break LiveExit::MediaLost(format!(
                            "UDP {:.1} s 无有效下行",
                            policy.media_timeout_ms as f64 / 1000.0
                        ));
                    }
                }
            }
        };

        let (control_lost, reason) = match exit {
            LiveExit::Stop => break 'call Ok(()),
            LiveExit::Terminal(reason) => break 'call Err(reason),
            LiveExit::ControlLost(reason) => (true, reason),
            LiveExit::MediaLost(reason) => (false, reason),
        };

        // ---- 7. Reconnect: control (auto in Connection) and/or UDP media. ---
        if !shared.state.reconnect() {
            if shared.is_stopping() {
                break 'call Ok(());
            }
            break 'call Err("VoiceCall 状态异常：无法进入 Reconnecting".into());
        }
        let reconnect_started = Instant::now();
        let total = Duration::from_millis(policy.total_timeout_ms);
        shared.clear_rtt_tracker();
        shared.downlink_silence_ms.store(0, Ordering::Relaxed);
        shared.media_reset_seq.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut slot) = send_slot.lock() {
            *slot = None;
        }
        if let Some(tasks) = media.take() {
            tasks.stop().await;
        }
        let _ = live_session.take();
        print_reconnect_start(&reason, &policy);
        let old_voice_id = current_endpoint.voice.clone();
        let mut media_attempt: u32 = 1;
        let mut control_attempt_seen: u32 = 0;
        let mut next_attempt_at = if control_lost {
            Instant::now()
        } else {
            reconnect_started + Duration::from_millis(policy.delay_ms(1))
        };
        let giveup_reason = reason;

        let recovered: Result<(Arc<VoiceSession>, VoiceEndpoint, u32), String> = loop {
            if shared.is_stopping() {
                break 'call Ok(());
            }
            let elapsed = reconnect_started.elapsed();
            if elapsed >= total {
                let attempts = media_attempt.max(control_attempt_seen);
                shared.reconnect_giveups.fetch_add(1, Ordering::Relaxed);
                shared
                    .reconnect_total_ms
                    .fetch_add(elapsed.as_millis() as u64, Ordering::Relaxed);
                shared.set_reconnect(None);
                print_reconnect_giveup(attempts, elapsed, &giveup_reason);
                break 'call Err(format!(
                    "重连超时（已 {:.1} s，共 {attempts} 次）：{giveup_reason}",
                    elapsed.as_secs_f64()
                ));
            }
            shared
                .downlink_silence_ms
                .store(elapsed.as_millis() as u64, Ordering::Relaxed);
            let _ = poll_control(
                &connection,
                &mut last_revision,
                &mut last_status,
                &mut latest_slots,
            );
            if last_status.phase == "disconnected" {
                let attempts = media_attempt.max(control_attempt_seen);
                shared.reconnect_giveups.fetch_add(1, Ordering::Relaxed);
                shared
                    .reconnect_total_ms
                    .fetch_add(elapsed.as_millis() as u64, Ordering::Relaxed);
                shared.set_reconnect(None);
                let message = format!("控制连接已断开：{}", last_status.message);
                print_reconnect_giveup(attempts, elapsed, &message);
                break 'call Err(message);
            }
            if last_status.phase == "reconnecting" {
                let status_attempt = last_status
                    .reconnect
                    .as_ref()
                    .map_or(1, |info| info.attempt.max(1));
                control_attempt_seen = control_attempt_seen.max(status_attempt);
                let attempt = media_attempt.max(control_attempt_seen);
                let next_delay = last_status
                    .reconnect
                    .as_ref()
                    .map_or(0, |info| info.next_delay_ms);
                shared.set_reconnect(Some(ReconnectStatus {
                    attempt,
                    elapsed_ms: elapsed.as_millis() as u64,
                    next_delay_ms: next_delay,
                    reason: giveup_reason.clone(),
                }));
                let wait = (next_attempt_at.saturating_duration_since(Instant::now()))
                    .min(CONNECTION_POLL);
                tokio::select! {
                    _ = wait_for_stop(&mut stop_rx) => break 'call Ok(()),
                    _ = tokio::time::sleep(wait) => {}
                }
                continue;
            }
            if last_status.phase != "connected" {
                tokio::select! {
                    _ = wait_for_stop(&mut stop_rx) => break 'call Ok(()),
                    _ = tokio::time::sleep(CONNECTION_POLL) => {}
                }
                continue;
            }

            let now = Instant::now();
            if now < next_attempt_at {
                let attempt = media_attempt.max(control_attempt_seen);
                let remaining = next_attempt_at.saturating_duration_since(now).as_millis() as u64;
                shared.set_reconnect(Some(ReconnectStatus {
                    attempt,
                    elapsed_ms: elapsed.as_millis() as u64,
                    next_delay_ms: remaining,
                    reason: giveup_reason.clone(),
                }));
                let wait =
                    Duration::from_millis(remaining.min(CONNECTION_POLL.as_millis() as u64).max(1));
                tokio::select! {
                    _ = wait_for_stop(&mut stop_rx) => break 'call Ok(()),
                    _ = tokio::time::sleep(wait) => {}
                }
                continue;
            }

            let attempt = media_attempt.max(control_attempt_seen);
            shared.reconnect_attempts.fetch_add(1, Ordering::Relaxed);
            shared.set_reconnect(Some(ReconnectStatus {
                attempt,
                elapsed_ms: elapsed.as_millis() as u64,
                next_delay_ms: 0,
                reason: giveup_reason.clone(),
            }));
            if connection
                .send(Command::Voice {
                    request: format!("call-reconnect-{media_attempt}"),
                })
                .is_err()
            {
                media_attempt = media_attempt.saturating_add(1);
                next_attempt_at =
                    Instant::now() + Duration::from_millis(policy.delay_ms(media_attempt));
                continue;
            }

            let wait_start = Instant::now();
            let wait_limit = Duration::from_secs(10).min(
                total
                    .saturating_sub(reconnect_started.elapsed())
                    .max(Duration::from_millis(100)),
            );
            let mut new_endpoint: Option<VoiceEndpoint> = None;
            let mut new_server_id = String::new();
            while wait_start.elapsed() < wait_limit && reconnect_started.elapsed() < total {
                if shared.is_stopping() {
                    break 'call Ok(());
                }
                let _ = poll_control(
                    &connection,
                    &mut last_revision,
                    &mut last_status,
                    &mut latest_slots,
                );
                if last_status.phase == "reconnecting" || last_status.phase == "disconnected" {
                    break;
                }
                if let Some(candidate) = &last_status.voice_endpoint
                    && candidate.voice != old_voice_id
                {
                    new_endpoint = Some(candidate.clone());
                    new_server_id = last_status.server_id.clone();
                    break;
                }
                tokio::select! {
                    _ = wait_for_stop(&mut stop_rx) => break 'call Ok(()),
                    _ = tokio::time::sleep(CONNECTION_POLL) => {}
                }
            }
            let Some(new_endpoint) = new_endpoint else {
                media_attempt = media_attempt.saturating_add(1);
                next_attempt_at =
                    Instant::now() + Duration::from_millis(policy.delay_ms(media_attempt));
                continue;
            };

            let remaining = total
                .saturating_sub(reconnect_started.elapsed())
                .max(Duration::from_millis(100));
            let connect_wait = remaining.min(Duration::from_secs(12));
            let connect_result = tokio::select! {
                _ = wait_for_stop(&mut stop_rx) => break 'call Ok(()),
                result = tokio::time::timeout(
                    connect_wait,
                    VoiceSession::connect(&new_endpoint, &identity, &new_server_id),
                ) => result,
            };
            let new_session = match connect_result {
                Ok(Ok(session)) => Arc::new(session),
                _ => {
                    media_attempt = media_attempt.saturating_add(1);
                    next_attempt_at =
                        Instant::now() + Duration::from_millis(policy.delay_ms(media_attempt));
                    continue;
                }
            };
            if connection
                .send(Command::Controls {
                    request: "call-controls".into(),
                    send: true,
                    receive: true,
                })
                .is_err()
            {
                media_attempt = media_attempt.saturating_add(1);
                next_attempt_at =
                    Instant::now() + Duration::from_millis(policy.delay_ms(media_attempt));
                continue;
            }
            break Ok((new_session, new_endpoint, attempt));
        };

        let (new_session, new_endpoint, attempts_used) = match recovered {
            Ok(value) => value,
            Err(error) => break 'call Err(error),
        };
        let elapsed = reconnect_started.elapsed();
        shared.set_rtt_tracker(new_session.rtt_tracker());
        shared.downlink_silence_ms.store(0, Ordering::Relaxed);
        if let Ok(mut slot) = send_slot.lock() {
            *slot = Some(new_session.clone());
        }
        if !shared.state.recovered() {
            if shared.is_stopping() {
                break 'call Ok(());
            }
            break 'call Err("VoiceCall 状态异常：无法从 Reconnecting 恢复 Live".into());
        }
        media = Some(MediaTasks::spawn(
            &shared,
            &new_session,
            frame_tx.clone(),
            dump_arrivals_sink.clone(),
        ));
        live_session = Some(new_session.clone());
        current_endpoint = new_endpoint;
        let _ = slot_tx.try_send(latest_slots.clone());
        slots_unsent = false;
        shared.set_reconnect(None);
        shared.reconnect_successes.fetch_add(1, Ordering::Relaxed);
        shared
            .reconnect_total_ms
            .fetch_add(elapsed.as_millis() as u64, Ordering::Relaxed);
        shared.media_rehandshakes.fetch_add(1, Ordering::Relaxed);
        print_reconnect_ok(attempts_used, elapsed);
        let now = Instant::now();
        live_since = now;
        media_live_since = now;
        last_input_change = now;
        last_output_change = now;
        let after = audio.stats();
        last_input_callbacks = after.input_callbacks;
        last_output_callbacks = after.output_callbacks;
        last_media_faults = shared.media_faults.load(Ordering::Relaxed);
        jitter_events = JitterEventDetector::new(JitterEventConfig::default());
        control_generation = last_status.generation;
    };

    let flush_now = Instant::now();
    let flush_live_ms = flush_now.saturating_duration_since(live_since).as_millis() as u64;
    for event in jitter_events.finish(flush_now, now_unix_ms(), flush_live_ms) {
        emit_jitter_event(&shared, &event);
    }

    // ---- 8. Teardown. -----------------------------------------------------
    match &outcome {
        Ok(()) => {
            if !shared.is_stopping() {
                shared.state.stop();
                let _ = shared.stop_tx.send_replace(true);
            }
        }
        Err(reason) => shared.fail(reason),
    }
    let _ = connection.send(Command::Controls {
        request: "call-stop".into(),
        send: false,
        receive: false,
    });
    if let Ok(mut slot) = send_slot.lock() {
        *slot = None;
    }
    drop(ticker);
    drop(audio);
    if let Some(tasks) = media.take() {
        tasks.stop().await;
    }
    let _ = live_session.take();
    send_task.abort();
    let _ = send_task.await;
    if let Some(handle) = dump_sent_handle {
        handle.finish(Some(shared.capture_frames.load(Ordering::Relaxed)));
    }
    if let Some(handle) = dump_mix_handle {
        handle.finish(None);
    }
    if let Some(handle) = dump_arrivals_handle {
        handle.finish();
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(slot: u8, seq: u16) -> AudioFrame {
        AudioFrame {
            slot,
            priority: false,
            epoch: 7,
            seq,
            ts: u32::from(seq) * 960,
            bytes: vec![0u8; 8],
        }
    }

    // ---- state machine ----------------------------------------------------

    #[test]
    fn state_machine_follows_the_expected_phases() {
        let state = CallState::new();
        assert_eq!(state.phase(), CallPhase::Idle);
        assert!(!state.audio_send_enabled());
        assert!(!state.audio_play_enabled());

        assert!(state.begin());
        assert_eq!(state.phase(), CallPhase::WaitingEndpoint);
        assert!(!state.begin(), "begin twice must be rejected");
        assert!(state.endpoint_received());
        assert_eq!(state.phase(), CallPhase::Handshaking);
        assert!(
            !state.endpoint_received(),
            "endpoint twice must be rejected"
        );
        assert!(state.session_ready());
        assert_eq!(state.phase(), CallPhase::Live);
        assert!(state.audio_send_enabled());
        assert!(state.audio_play_enabled());
        assert!(!state.session_ready(), "ready twice must be rejected");
        assert!(state.stop());
        assert_eq!(state.phase(), CallPhase::Stopped);
        assert!(state.stop(), "stop must be idempotent");
    }

    #[test]
    fn live_reconnecting_roundtrip_disables_audio_and_can_fail_or_stop() {
        let state = CallState::new();
        assert!(state.begin());
        assert!(state.endpoint_received());
        assert!(state.session_ready());
        assert!(state.reconnect());
        assert_eq!(state.phase(), CallPhase::Reconnecting);
        assert!(!state.audio_send_enabled());
        assert!(!state.audio_play_enabled());
        assert!(!state.is_stopping());
        assert!(!state.reconnect(), "Reconnecting→Reconnecting is rejected");
        assert!(state.recovered());
        assert_eq!(state.phase(), CallPhase::Live);
        assert!(state.audio_send_enabled());
        assert!(state.audio_play_enabled());

        let state = CallState::new();
        assert!(state.begin());
        assert!(state.endpoint_received());
        assert!(state.session_ready());
        assert!(state.reconnect());
        assert!(state.fail());
        assert_eq!(state.phase(), CallPhase::Failed);
        assert!(state.is_stopping());

        let state = CallState::new();
        assert!(state.begin());
        assert!(state.endpoint_received());
        assert!(state.session_ready());
        assert!(state.reconnect());
        assert!(state.stop());
        assert_eq!(state.phase(), CallPhase::Stopped);
        assert!(!state.recovered());
    }

    #[test]
    fn illegal_transitions_are_rejected() {
        let state = CallState::new();
        assert!(!state.endpoint_received());
        assert!(!state.session_ready());
        assert!(!state.fail());
        // Fail from a waiting state works and is terminal for active events.
        assert!(state.begin());
        assert!(state.fail());
        assert_eq!(state.phase(), CallPhase::Failed);
        assert!(!state.endpoint_received());
        assert!(!state.session_ready());
        assert!(state.is_stopping());
        // stop from Failed still settles on Stopped.
        assert!(state.stop());
        assert_eq!(state.phase(), CallPhase::Stopped);

        let state = CallState::new();
        assert!(state.begin());
        assert!(state.endpoint_received());
        assert!(state.fail());
        assert_eq!(state.phase(), CallPhase::Failed);
    }

    // ---- mute / deafen gates ---------------------------------------------

    #[test]
    fn mute_disables_sending_but_not_playback_and_keeps_the_call_live() {
        let state = CallState::new();
        assert!(state.begin());
        assert!(state.endpoint_received());
        assert!(state.session_ready());

        assert!(state.audio_send_enabled());
        assert!(state.audio_play_enabled());

        state.set_muted(true);
        assert!(state.is_muted());
        assert!(!state.audio_send_enabled(), "muted must not send");
        assert!(state.audio_play_enabled(), "muted still plays");
        assert_eq!(state.phase(), CallPhase::Live, "mute must not change phase");

        state.set_muted(false);
        assert!(!state.is_muted());
        assert!(state.audio_send_enabled());

        // Mute before going live never enables sending.
        let state = CallState::new();
        state.set_muted(true);
        state.begin();
        state.endpoint_received();
        state.session_ready();
        assert!(!state.audio_send_enabled());
        assert!(state.audio_play_enabled());
    }

    #[test]
    fn deafen_disables_playback_but_not_sending() {
        let state = CallState::new();
        assert!(state.begin());
        assert!(state.endpoint_received());
        assert!(state.session_ready());

        state.set_deafened(true);
        assert!(state.is_deafened());
        assert!(!state.audio_play_enabled(), "deafened must not play");
        assert!(state.audio_send_enabled(), "deafened still sends");
        assert_eq!(state.phase(), CallPhase::Live);

        state.set_deafened(false);
        assert!(state.audio_play_enabled());

        // Both flags: neither send nor play.
        state.set_muted(true);
        state.set_deafened(true);
        assert!(!state.audio_send_enabled());
        assert!(!state.audio_play_enabled());

        // stop disables both and ignores later setter calls.
        state.stop();
        state.set_muted(false);
        state.set_deafened(false);
        assert!(!state.audio_send_enabled());
        assert!(!state.audio_play_enabled());
        assert_eq!(state.phase(), CallPhase::Stopped);
    }

    // ---- send scheduler: seq/ts advance while suppressed + wraps -----------

    fn sine_frame(amplitude: i16, index: usize) -> [i16; FRAME_SAMPLES] {
        let mut out = [0i16; FRAME_SAMPLES];
        for (k, slot) in out.iter_mut().enumerate() {
            let t = (index * FRAME_SAMPLES + k) as f64 / 48_000.0;
            *slot = (f64::from(amplitude) * (2.0 * std::f64::consts::PI * 1000.0 * t).sin()).round()
                as i16;
        }
        out
    }

    fn quiet_frame(index: usize) -> [i16; FRAME_SAMPLES] {
        sine_frame(20, index) // RMS ≈ 14, below the default threshold 60
    }

    fn loud_frame(index: usize) -> [i16; FRAME_SAMPLES] {
        sine_frame(10_000, index) // RMS ≈ 7071, above the threshold
    }

    fn seqs(frames: &[OutgoingFrame]) -> Vec<u16> {
        frames.iter().map(|frame| frame.seq).collect()
    }

    #[test]
    fn send_scheduler_advances_seq_ts_while_suppressed_and_wraps() {
        let mut scheduler = SendScheduler::new(3);
        for _ in 0..3 {
            let (frames, _) = scheduler.push([0i16; FRAME_SAMPLES], false);
            assert!(frames.is_empty());
        }
        // Suppressed frames still advanced the capture clock; opening flushes
        // the three pre-roll frames, then the current frame: contiguous 0..=3.
        let (frames, flushed) = scheduler.push([0i16; FRAME_SAMPLES], true);
        assert_eq!(flushed, 3);
        assert_eq!(seqs(&frames), vec![0, 1, 2, 3]);
        assert_eq!(
            frames.iter().map(|f| f.ts).collect::<Vec<_>>(),
            vec![0, 960, 1920, 2880]
        );

        scheduler.next_index = u32::from(u16::MAX);
        let (frames, _) = scheduler.push([0i16; FRAME_SAMPLES], true);
        assert_eq!(seqs(&frames), vec![u16::MAX]);
        assert_eq!(frames[0].ts, 62_913_600);
        let (frames, _) = scheduler.push([0i16; FRAME_SAMPLES], true);
        assert_eq!(seqs(&frames), vec![0], "seq wraps at u16");
        assert_eq!(frames[0].ts, 62_914_560);

        scheduler.next_index = 4_473_925;
        let (frames, _) = scheduler.push([0i16; FRAME_SAMPLES], true);
        assert_eq!(frames[0].seq, 17_477);
        assert_eq!(frames[0].ts, 4_473_925u32.wrapping_mul(960));
    }

    #[test]
    fn reconnect_discards_pre_roll_but_keeps_seq_and_ts_monotonic() {
        let mut scheduler = SendScheduler::new(3);
        for _ in 0..3 {
            let (frames, flushed) = scheduler.push([0i16; FRAME_SAMPLES], false);
            assert!(frames.is_empty());
            assert_eq!(flushed, 0);
        }
        scheduler.discard_for_reconnect();
        let (frames, flushed) = scheduler.push([1i16; FRAME_SAMPLES], true);
        assert_eq!(flushed, 0, "outage pre-roll must not be flushed");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].seq, 3);
        assert_eq!(frames[0].ts, 3 * 960);
    }

    // ---- energy VAD: threshold, hangover, pre-roll -------------------------

    #[test]
    fn vad_gate_uses_threshold_and_hangover() {
        let config = VadConfig::default();
        let mut gate = VadGate::new(config);
        assert!(!gate.update(0));
        assert!(!gate.update(59));
        assert!(gate.update(60), "RMS at the threshold counts as speech");
        for step in 0..15 {
            assert!(gate.update(0), "hangover frame {step}");
        }
        assert!(!gate.update(0), "gate closes after 15 hangover frames");
        assert!(gate.update(60), "speech reopens immediately");
        assert!(gate.update(0));
        let mut disabled = VadGate::new(VadConfig {
            enabled: false,
            ..config
        });
        assert!(disabled.update(0), "disabled VAD always sends");
    }

    #[test]
    fn vad_pre_roll_sends_the_three_low_volume_frames_first_with_contiguous_seq() {
        let vad_config = VadConfig::default();
        let mut vad = VadGate::new(vad_config);
        let mut scheduler = SendScheduler::new(vad_config.pre_roll_frames);
        let mut emitted: Vec<OutgoingFrame> = Vec::new();

        // 5 quiet frames (0..=4): suppressed; the ring keeps only the last 3.
        for index in 0..5 {
            let frame = quiet_frame(index);
            let gate = vad.update(frame_rms(&frame));
            let (frames, flushed) = scheduler.push(frame, gate);
            assert!(frames.is_empty());
            assert_eq!(flushed, 0);
        }

        // First loud frame (index 5) opens the gate: pre-roll 2,3,4 then 5.
        let frame = loud_frame(5);
        let gate = vad.update(frame_rms(&frame));
        let (frames, flushed) = scheduler.push(frame, gate);
        assert_eq!(flushed, 3);
        assert_eq!(seqs(&frames), vec![2, 3, 4, 5]);
        assert_eq!(
            frames.iter().map(|f| f.ts).collect::<Vec<_>>(),
            vec![1920, 2880, 3840, 4800]
        );
        // The FIRST packet is the low-volume pre-roll frame (capture index 2).
        assert_eq!(frames[0].pcm, quiet_frame(2));
        assert!(frame_rms(&frames[0].pcm) < vad_config.rms_threshold);
        assert!(frame_rms(&frames[3].pcm) >= vad_config.rms_threshold);
        emitted.extend(frames);

        // Following loud frames go out one per frame, seq continuous.
        for index in 6..8 {
            let frame = loud_frame(index);
            let gate = vad.update(frame_rms(&frame));
            let (frames, flushed) = scheduler.push(frame, gate);
            assert_eq!(flushed, 0);
            assert_eq!(seqs(&frames), vec![index as u16]);
            emitted.extend(frames);
        }
        assert_eq!(seqs(&emitted), vec![2, 3, 4, 5, 6, 7]);

        // Hangover: 15 quiet frames still go out (indices 8..=22), then stop.
        for index in 8..24 {
            let frame = quiet_frame(index);
            let gate = vad.update(frame_rms(&frame));
            let (frames, _) = scheduler.push(frame, gate);
            if index < 8 + 15 {
                assert_eq!(seqs(&frames), vec![index as u16], "hangover {index}");
                emitted.extend(frames);
            } else {
                assert!(frames.is_empty(), "gate closes after 15 hangover frames");
            }
        }
        assert_eq!(emitted.last().unwrap().seq, 22);

        // 17 more quiet frames (24..=40): closed; pre-roll keeps 38,39,40.
        for index in 24..=40 {
            let frame = quiet_frame(index);
            let gate = vad.update(frame_rms(&frame));
            let (frames, _) = scheduler.push(frame, gate);
            assert!(frames.is_empty());
        }
        // Loud frame 41 opens the gate: pre-roll 38,39,40 then 41.
        let frame = loud_frame(41);
        let gate = vad.update(frame_rms(&frame));
        let (frames, flushed) = scheduler.push(frame, gate);
        assert_eq!(flushed, 3);
        assert_eq!(seqs(&frames), vec![38, 39, 40, 41]);
        assert_eq!(frames[0].pcm, quiet_frame(38));
        assert!(frame_rms(&frames[0].pcm) < vad_config.rms_threshold);
        assert!(frames.windows(2).all(|w| w[1].seq == w[0].seq + 1));
        assert!(frames.iter().all(|f| f.ts == u32::from(f.seq) * 960));
    }

    // ---- PTT: release delay (default 100 ms), pre-roll on press ------------

    #[test]
    fn ptt_release_holds_for_the_configured_delay_then_stops() {
        // Default: 100 ms = 5 frames after the last pressed frame.
        let mut ptt = PttGate::new(DEFAULT_PTT_RELEASE_DELAY_MS);
        assert!(!ptt.update(false));
        assert!(ptt.update(true));
        assert!(ptt.update(true));
        for step in 0..5 {
            assert!(ptt.update(false), "release hold frame {step}");
        }
        assert!(!ptt.update(false), "stops after the 100 ms release hold");
        assert!(!ptt.update(false));
        assert!(ptt.update(true), "pressing again resumes immediately");

        // Configurable: 40 ms = 2 frames.
        let mut short = PttGate::new(40);
        assert!(short.update(true));
        assert!(short.update(false));
        assert!(short.update(false));
        assert!(!short.update(false));
        // 0 ms: immediate stop.
        let mut zero = PttGate::new(0);
        assert!(zero.update(true));
        assert!(!zero.update(false));
    }

    #[test]
    fn ptt_press_flushes_pre_roll_and_release_delay_keeps_tail_frames() {
        let mut ptt = PttGate::new(DEFAULT_PTT_RELEASE_DELAY_MS);
        let mut scheduler = SendScheduler::new(3);
        let mut emitted: Vec<OutgoingFrame> = Vec::new();
        // 4 released frames: buffered only (0..=3), ring keeps 1,2,3.
        for index in 0..4 {
            let (frames, _) = scheduler.push(quiet_frame(index), ptt.update(false));
            assert!(frames.is_empty());
        }
        // Press at frame 4: pre-roll 1,2,3 then 4.
        let (frames, flushed) = scheduler.push(quiet_frame(4), ptt.update(true));
        assert_eq!(flushed, 3);
        assert_eq!(seqs(&frames), vec![1, 2, 3, 4]);
        emitted.extend(frames);
        let (frames, _) = scheduler.push(quiet_frame(5), ptt.update(true));
        assert_eq!(seqs(&frames), vec![5]);
        emitted.extend(frames);
        // Released at 6: 5 hold frames (6..=10) still go out.
        for index in 6..=10 {
            let (frames, _) = scheduler.push(quiet_frame(index), ptt.update(false));
            assert_eq!(seqs(&frames), vec![index as u16], "release hold {index}");
            emitted.extend(frames);
        }
        let (frames, _) = scheduler.push(quiet_frame(11), ptt.update(false));
        assert!(frames.is_empty());
        assert_eq!(seqs(&emitted), (1..=10).collect::<Vec<u16>>());
    }

    // ---- playback pump: arrival time vs ticker time ------------------------

    #[test]
    fn playback_pump_uses_the_queued_arrival_time_not_the_tick_time() {
        let (frame_tx, frame_rx) = sync_channel(128);
        let (slot_tx, slot_rx) = sync_channel(8);
        slot_tx.send(vec![1]).unwrap();
        // This test asserts the legacy EWMA adaptive-target response; N6's
        // histogram target is covered by the jitter/replay tests.
        let legacy_mixer = || MixerConfig {
            jitter: crate::jitter::legacy_ewma_config(),
            ..MixerConfig::default()
        };
        let mut pump = PlaybackPump::new(legacy_mixer(), frame_rx, slot_rx);
        let base = Instant::now();

        // Regular 20 ms arrival spacing for consecutive sequence numbers.
        for seq in 0..40u16 {
            let arrival = base + Duration::from_millis(20 * u64::from(seq));
            frame_tx.send((frame(1, seq), arrival)).unwrap();
        }
        // Tick at deliberately irregular, late "now" instants. If the ticker
        // used `now` for Mixer.push (instead of the queued arrival), these 40
        // frames would all share one arrival and the jitter estimate / target
        // delay would explode. Correct arrival timestamps keep jitter ~0.
        for step in 0..10u64 {
            pump.tick(base + Duration::from_millis(500 + step * 137), false);
        }
        assert_eq!(
            pump.mixer.max_target_delay_ms(),
            Some(60),
            "regular 20 ms arrivals must keep the 60 ms base target even with irregular tick times"
        );

        // Contrast: truly late arrivals (40 ms apart for 20 ms frames) do
        // raise the adaptive target — proving the mixer sees arrival jitter.
        let (frame_tx, frame_rx) = sync_channel(128);
        let (slot_tx, slot_rx) = sync_channel(8);
        slot_tx.send(vec![1]).unwrap();
        let mut pump = PlaybackPump::new(legacy_mixer(), frame_rx, slot_rx);
        for seq in 0..30u16 {
            let arrival = base + Duration::from_millis(40 * u64::from(seq));
            frame_tx.send((frame(1, seq), arrival)).unwrap();
        }
        for step in 0..5u64 {
            pump.tick(base + Duration::from_millis(1500 + step * 20), false);
        }
        let raised = pump.mixer.max_target_delay_ms().unwrap();
        assert!(
            raised > 60,
            "late arrivals must raise the adaptive target, got {raised} ms"
        );
    }

    #[test]
    fn playback_pump_deafen_writes_silence_and_tracks_buffered_packets() {
        let (frame_tx, frame_rx) = sync_channel(128);
        let (slot_tx, slot_rx) = sync_channel(8);
        slot_tx.send(vec![2]).unwrap();
        let mut pump = PlaybackPump::new(MixerConfig::default(), frame_rx, slot_rx);
        let base = Instant::now();
        for seq in 0..8u16 {
            frame_tx
                .send((
                    frame(2, seq),
                    base + Duration::from_millis(20 * u64::from(seq)),
                ))
                .unwrap();
        }
        let out = pump.tick(base + Duration::from_millis(500), true);
        assert!(
            out.iter().all(|&sample| sample == 0),
            "deafen must output silence"
        );
        assert_eq!(pump.deafened_output_frames, 1);
        assert!(
            pump.mixer.stats().mixed_frames >= 1,
            "the mixer still ticks while deafened"
        );
        assert_eq!(pump.mixer.speaker_count(), 1);
        assert!(pump.jitter_buffered_packets_max >= 1);
        // Without deafen the mixer produces the normal (non-silent) output.
        let out = pump.tick(base + Duration::from_millis(520), false);
        assert!(pump.deafened_output_frames == 1, "no extra deafen frame");
        assert!(out.iter().any(|&sample| sample != 0) || pump.mixer.stats().mixed_frames > 1);
    }

    #[test]
    fn playback_pump_applies_slot_updates_before_pushing_frames() {
        let (frame_tx, frame_rx) = sync_channel(16);
        let (slot_tx, slot_rx) = sync_channel(8);
        let mut pump = PlaybackPump::new(MixerConfig::default(), frame_rx, slot_rx);
        let base = Instant::now();
        // Frame for an unknown slot first, then the snapshot's slot list.
        frame_tx.send((frame(5, 0), base)).unwrap();
        slot_tx.send(vec![5]).unwrap();
        pump.tick(base + Duration::from_millis(100), false);
        assert!(pump.mixer.is_known_slot(5));
        assert_eq!(pump.mixer.speaker_count(), 1);
        assert_eq!(pump.mixer.pending_unknown_len(5), 0);
    }

    // ---- input RMS stats + VAD/PTT/stream-error defaults -------------------

    #[test]
    fn frame_rms_and_one_second_max_window() {
        assert_eq!(frame_rms(&[0i16; FRAME_SAMPLES]), 0);
        assert_eq!(frame_rms(&[1000i16; FRAME_SAMPLES]), 1000);
        let loud = frame_rms(&loud_frame(0));
        assert!((i32::from(loud) - 7071).abs() < 40, "sine RMS {loud}");
        let quiet = frame_rms(&quiet_frame(0));
        assert!(quiet < DEFAULT_VAD_RMS_THRESHOLD, "quiet RMS {quiet}");
        assert!(loud >= DEFAULT_VAD_RMS_THRESHOLD);

        let mut meter = RmsMeter::new();
        for index in 0..50 {
            meter.push(if index == 10 { 500 } else { 10 });
        }
        assert_eq!(meter.push(10), 500, "spike still inside the 1 s window");
        let mut last = 500;
        for _ in 0..10 {
            last = meter.push(10);
        }
        assert_eq!(last, 10, "max drops once the spike left the 1 s window");
    }

    #[test]
    fn mute_overrides_ptt_and_vad_content_gates() {
        let state = CallState::new();
        assert!(state.begin());
        assert!(state.endpoint_received());
        assert!(state.session_ready());
        // VAD mode: ptt_pressed is irrelevant; the VAD gate decides.
        assert!(send_allowed(&state, true));
        assert!(!send_allowed(&state, false));
        state.set_ptt(true);
        assert!(send_allowed(&state, true), "VAD mode ignores ptt state");

        state.set_ptt_mode(true);
        assert!(state.is_ptt_mode());
        let mut ptt = PttGate::new(DEFAULT_PTT_RELEASE_DELAY_MS);
        assert!(!send_allowed(&state, ptt.update(false)));
        state.set_ptt(true);
        assert!(send_allowed(&state, ptt.update(true)));
        // Mute wins over PTT.
        state.set_muted(true);
        assert!(!send_allowed(&state, ptt.update(true)));
        state.set_muted(false);
        assert!(send_allowed(&state, ptt.update(true)));
        // Stop disables everything.
        state.stop();
        assert!(!send_allowed(&state, true));
    }

    #[test]
    fn default_gating_and_watchdog_values_match_the_agreed_defaults() {
        let config = CallConfig::default();
        assert!(config.vad.enabled);
        assert_eq!(config.vad.rms_threshold, 60);
        assert_eq!(config.vad.hangover_frames, 15);
        assert_eq!(config.vad.pre_roll_frames, 3);
        assert_eq!(config.ptt_release_delay_ms, 100);
        assert!(!config.ptt_mode);
        assert_eq!(config.device_stall_timeout, Duration::from_secs(2));
        assert_eq!(config.device_stall_grace, Duration::from_secs(3));
        assert_eq!(DEFAULT_VAD_RMS_THRESHOLD, 60);
        assert_eq!(DEFAULT_PTT_RELEASE_DELAY_MS, 100);
        assert!(config.dump_sent.is_none());
        assert!(config.dump_mix.is_none());
        assert!(config.dump_arrivals.is_none());
        assert_eq!(config.mixer.jitter.base_delay_ms, 60);
        assert_eq!(config.mixer.jitter.min_delay_ms, 60);
        assert_eq!(config.mixer.jitter.adaptive_factor, 2.0);
        assert_eq!(config.mixer.jitter.jitter_smoothing, 16.0);
        // N6 is the approved default; 4a catch-up is on by default (--no-catchup opts out).
        assert_eq!(config.mixer.jitter.max_delay_ms, 120);
        assert_eq!(
            config.mixer.jitter.target_mode,
            crate::jitter::TargetMode::Histogram
        );
        assert_eq!(config.mixer.jitter.histogram_quantile, 0.95);
        assert_eq!(config.mixer.jitter.histogram_slow_forgetting, 0.999);
        assert_eq!(config.mixer.jitter.histogram_fast_forgetting, 0.99);
        assert_eq!(config.mixer.jitter.histogram_min_packets, 100);
        assert_eq!(config.mixer.jitter.warmup_packets, 4);
        assert_eq!(config.mixer.jitter.warmup_jump_frames, 5);
        assert_eq!(config.mixer.jitter.end_grace_ms, 60);
        assert!(config.mixer.jitter.catchup.enabled);
        assert!(config.mixer.jitter.catchup.emergency_enabled);
        // 7a P6: fixed FEC hint20 is the default; --no-fec restores the old path.
        assert!(config.fec.enabled);
        assert_eq!(config.fec.fixed_loss_perc, 20);
        assert_eq!(config.fec.bitrate_bps, 32_000);
        assert_eq!(config.fec.max_avg_bitrate_bps, 40_000);
    }

    #[test]
    fn stream_error_classification_is_benign_only_for_xrun_and_device_changed() {
        assert!(!is_fatal_stream_error("Xrun"));
        assert!(!is_fatal_stream_error("DeviceChanged"));
        for kind in [
            "DeviceNotAvailable",
            "BackendError",
            "StreamInvalidated",
            "PermissionDenied",
            "HostUnavailable",
            "UnknownVariant",
        ] {
            assert!(is_fatal_stream_error(kind), "{kind} should be fatal");
        }
    }

    #[test]
    fn latency_estimate_sums_the_six_terms_plus_resampler_delays() {
        let rtt = RttStats {
            last_ms: 20.0,
            min_ms: 8.0,
            mean_ms: 9.0,
            median_ms: 10.0,
            samples: 3,
            age_ms: 500,
        };
        let estimate =
            estimate_latency(Some(&rtt), Some(60), 3.0, 480, 48_000, 320, 480, 48_000, 0)
                .expect("jitter target + RTT yields an estimate");
        assert_eq!(estimate.capture_frame_ms, 20.0);
        assert!((estimate.capture_callback_ms - 10.0).abs() < 1e-4);
        assert!((estimate.capture_resample_ms - 320.0 / 48.0).abs() < 1e-4);
        assert!((estimate.network_one_way_ms - 5.0).abs() < 1e-5);
        assert_eq!(estimate.jitter_target_ms, 60);
        assert!((estimate.playback_ring_ms - 60.0).abs() < 1e-4);
        assert!((estimate.output_callback_ms - 10.0).abs() < 1e-4);
        assert_eq!(estimate.output_resample_ms, 0.0);
        let expected = 20.0 + 10.0 + 320.0 / 48.0 + 5.0 + 60.0 + 60.0 + 10.0;
        assert!((estimate.total_ms - expected).abs() < 1e-3);
        // Half of the fresh median RTT (10 ms), not the 20 ms last sample; the
        // label in the call log says "本端到服务器 RTT/2".
        assert!((estimate.network_one_way_ms - rtt.median_ms as f32 / 2.0).abs() < 1e-5);
        assert!(
            (estimate.network_one_way_ms - rtt.last_ms as f32 / 2.0).abs() > 1.0,
            "must not use last/2"
        );

        // Missing remote audio (jitter target) or missing RTT -> no estimate.
        assert!(estimate_latency(None, Some(60), 3.0, 480, 48_000, 0, 480, 48_000, 0).is_none());
        assert!(estimate_latency(Some(&rtt), None, 3.0, 480, 48_000, 0, 480, 48_000, 0).is_none());
    }

    #[test]
    fn latency_estimate_handles_fake_audio_zero_values_and_negative_ring_level() {
        let rtt = RttStats {
            last_ms: 0.4,
            min_ms: 0.4,
            mean_ms: 0.4,
            median_ms: 0.4,
            samples: 1,
            age_ms: 120,
        };
        // FakeAudio: callback frames/rates are all zero, ring is 0.
        let fake = estimate_latency(Some(&rtt), Some(60), 0.0, 0, 0, 0, 0, 0, 0).unwrap();
        assert_eq!(fake.capture_callback_ms, 0.0);
        assert_eq!(fake.output_callback_ms, 0.0);
        assert_eq!(fake.capture_resample_ms, 0.0);
        assert_eq!(fake.output_resample_ms, 0.0);
        assert_eq!(fake.playback_ring_ms, 0.0);
        assert!((fake.network_one_way_ms - 0.2).abs() < 1e-5);
        assert!((fake.total_ms - (20.0 + 60.0 + 0.2)).abs() < 1e-3);
        // A small negative ring reading must not subtract latency.
        let clamped = estimate_latency(Some(&rtt), Some(60), -0.5, 0, 0, 0, 0, 0, 0).unwrap();
        assert_eq!(clamped.playback_ring_ms, 0.0);
        // Sanity: a ring level of 2.9 frames is 58 ms, the observed steady state.
        let ring = estimate_latency(Some(&rtt), Some(60), 2.9, 0, 0, 0, 0, 0, 0).unwrap();
        assert!((ring.playback_ring_ms - 58.0).abs() < 1e-3);
    }

    #[test]
    fn latency_estimate_uses_median_and_rejects_stale_rtt() {
        let fresh = RttStats {
            last_ms: 900.0,
            min_ms: 8.0,
            mean_ms: 190.0,
            median_ms: 12.0,
            samples: 5,
            age_ms: 250,
        };
        let estimate = estimate_latency(Some(&fresh), Some(60), 3.0, 0, 0, 0, 0, 0, 0).unwrap();
        assert!(
            (estimate.network_one_way_ms - 6.0).abs() < 1e-5,
            "network term must be median/2 (12/2=6), not last/2 (900/2=450)"
        );
        // Exactly at the staleness boundary is still fresh; one ms over is not.
        let boundary = RttStats {
            age_ms: 3000,
            ..fresh
        };
        assert!(estimate_latency(Some(&boundary), Some(60), 3.0, 0, 0, 0, 0, 0, 0).is_some());
        let stale = RttStats {
            age_ms: 3001,
            ..fresh
        };
        assert!(estimate_latency(Some(&stale), Some(60), 3.0, 0, 0, 0, 0, 0, 0).is_none());
        assert!(!stale.is_fresh());
        assert!(fresh.is_fresh());
    }

    #[test]
    fn stream_error_event_line_has_utc_kind_counts_and_rtt() {
        let error = CallStreamError {
            stream: "输入",
            kind: "Xrun",
            message: None,
            elapsed_ms: 2,
            wall_unix_ms: 1_700_000_001_234,
        };
        let stats = CallAudioStats {
            stream_errors: 1,
            stream_errors_xrun: 1,
            stream_errors_device_changed: 0,
            stream_errors_other: 0,
            ..CallAudioStats::default()
        };
        let line = format_stream_error_event(&error, &stats, Some(3.04), 42_300);
        assert!(
            line.starts_with(
                "[2023-11-14T22:13:21.234Z] stream_error: 输入流 Xrun（elapsed 2 ms）"
            ),
            "{line}"
        );
        assert!(line.contains("累计 Xrun=1 / DeviceChanged=0 / 其他=0"));
        assert!(line.contains("最近 RTT 3.0 ms（Live+42.3s）"));
        let no_rtt = format_stream_error_event(&error, &stats, None, 0);
        assert!(no_rtt.contains("最近 RTT —"));
        let with_message = CallStreamError {
            message: Some("headset removed".to_owned()),
            elapsed_ms: 7,
            ..error
        };
        let line = format_stream_error_event(&with_message, &stats, None, 0);
        assert!(line.contains("（elapsed 7 ms）：headset removed — 累计 Xrun=1"));
    }
}
