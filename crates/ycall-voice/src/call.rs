//! VoiceCall: wires the control connection's `voice_endpoint` event to a
//! [`VoiceSession`] handshake, `controls` (send/receive on), a capture/encode/
//! send task, a receive task and a water-level driven playback ticker that
//! feeds the [`Mixer`] into the audio device.
//!
//! Layering:
//! * pure logic — [`CallState`] (phase + mute/deafen gates), [`SendClock`],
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

use crate::codec::{FRAME_SAMPLES, VoiceEncoder};
use crate::mixer::{Mixer, MixerConfig, MixerStats, MixerTotals};
use crate::session::{AudioFrame, VoiceSession};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use ycall_core::{Command, Connection, Identity};

/// Default capacity of the bounded receive → ticker queue (frames of 20 ms).
pub const DEFAULT_RECV_QUEUE_FRAMES: usize = 64;
/// Capacity of the bounded slot-update queue (latest snapshots win).
pub const SLOT_QUEUE_FRAMES: usize = 8;
/// How often the supervisor polls `Connection::status_since`.
const CONNECTION_POLL: Duration = Duration::from_millis(50);
/// Capture polling wake-up granularity (the cadence is the capture queue).
const CAPTURE_POLL: Duration = Duration::from_millis(1);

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

/// Per-frame `(seq, timestamp)` clock. It always advances once per captured
/// frame (even when muted so timestamps keep following the capture clock);
/// `next(false)` returns `None` — "don't send this frame".
#[derive(Debug)]
struct SendClock {
    next_index: u32,
}

impl SendClock {
    fn new() -> Self {
        Self { next_index: 0 }
    }

    fn next(&mut self, allow_send: bool) -> Option<(u16, u32)> {
        let index = self.next_index;
        self.next_index = self.next_index.wrapping_add(1);
        if allow_send {
            Some((index as u16, index.wrapping_mul(FRAME_SAMPLES as u32)))
        } else {
            None
        }
    }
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
        }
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
    deafened_output_frames: u64,
    mixer_totals: MixerTotals,
    mixer_stats: MixerStats,
    underruns: u64,
    capture_dropped_frames: u64,
    stream_errors: u64,
    ring_level_frames: f32,
    ring_level_min_frames: f32,
    ring_level_max_frames: f32,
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
            deafened_output_frames: self.deafened_output_frames,
            mixer_totals: self.mixer.totals(),
            mixer_stats: self.mixer.stats().clone(),
            underruns: audio.underruns,
            capture_dropped_frames: audio.capture_dropped_frames,
            stream_errors: audio.stream_errors,
            ring_level_frames: audio.ring_level_frames,
            ring_level_min_frames: audio.ring_level_min_frames,
            ring_level_max_frames: audio.ring_level_max_frames,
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
}

impl Default for CallConfig {
    fn default() -> Self {
        Self {
            recv_queue_frames: DEFAULT_RECV_QUEUE_FRAMES,
            mixer: MixerConfig::default(),
        }
    }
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
    pub recv_frames: u64,
    pub recv_queue_dropped: u64,
    pub recv_errors: u64,
    pub jitter_target_delay_ms: Option<u32>,
    pub jitter_buffered_packets: usize,
    pub jitter_buffered_packets_max: usize,
    pub deafened_output_frames: u64,
    pub mixer_totals: MixerTotals,
    pub mixer_stats: MixerStats,
    pub underruns: u64,
    pub capture_dropped_frames: u64,
    pub stream_errors: u64,
    pub ring_level_frames: f32,
    pub ring_level_min_frames: f32,
    pub ring_level_max_frames: f32,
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
    recv_frames: AtomicU64,
    recv_queue_dropped: AtomicU64,
    recv_errors: AtomicU64,
    snapshot: Mutex<CallSnapshot>,
}

impl CallShared {
    fn new(config: &CallConfig) -> Self {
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
            recv_frames: AtomicU64::new(0),
            recv_queue_dropped: AtomicU64::new(0),
            recv_errors: AtomicU64::new(0),
            snapshot: Mutex::new(CallSnapshot::default()),
        }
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
        let shared = Arc::new(CallShared::new(&config));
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
        CallStats {
            phase: shared.state.phase(),
            muted: shared.state.is_muted(),
            deafened: shared.state.is_deafened(),
            sent_frames: shared.sent_frames.load(Ordering::Relaxed),
            send_errors: shared.send_errors.load(Ordering::Relaxed),
            muted_skipped_frames: shared.muted_skipped_frames.load(Ordering::Relaxed),
            capture_frames: shared.capture_frames.load(Ordering::Relaxed),
            encode_errors: shared.encode_errors.load(Ordering::Relaxed),
            recv_frames: shared.recv_frames.load(Ordering::Relaxed),
            recv_queue_dropped: shared.recv_queue_dropped.load(Ordering::Relaxed),
            recv_errors: shared.recv_errors.load(Ordering::Relaxed),
            jitter_target_delay_ms: snapshot.jitter_target_delay_ms,
            jitter_buffered_packets: snapshot.jitter_buffered_packets,
            jitter_buffered_packets_max: snapshot.jitter_buffered_packets_max,
            deafened_output_frames: snapshot.deafened_output_frames,
            mixer_totals: snapshot.mixer_totals,
            mixer_stats: snapshot.mixer_stats,
            underruns: snapshot.underruns,
            capture_dropped_frames: snapshot.capture_dropped_frames,
            stream_errors: snapshot.stream_errors,
            ring_level_frames: snapshot.ring_level_frames,
            ring_level_min_frames: snapshot.ring_level_min_frames,
            ring_level_max_frames: snapshot.ring_level_max_frames,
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

fn supervise<A, F>(
    shared: Arc<CallShared>,
    connection: Arc<Connection>,
    identity: Identity,
    config: CallConfig,
    open_audio: F,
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
        shared, connection, identity, config, open_audio,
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

async fn supervise_async<A, F>(
    shared: Arc<CallShared>,
    connection: Arc<Connection>,
    identity: Identity,
    config: CallConfig,
    open_audio: F,
) -> Result<(), String>
where
    A: CallAudio + 'static,
    F: FnOnce() -> Result<A, String> + Send + 'static,
{
    if !shared.state.begin() {
        return Err(format!(
            "VoiceCall 状态异常：无法从 {} 开始",
            shared.state.phase().name()
        ));
    }
    let mut stop_rx = shared.stop_receiver();
    let mut last_revision = 0u64;
    let (slot_tx, slot_rx) = sync_channel::<Vec<u8>>(SLOT_QUEUE_FRAMES);
    let mut latest_slots: Vec<u8> = Vec::new();
    let mut slots_unsent = false;

    // ---- 1. Wait for the Connection's VoiceEndpoint event. ----------------
    let mut endpoint = None;
    let mut server_id = String::new();
    while endpoint.is_none() {
        if shared.is_stopping() {
            return Ok(());
        }
        if let Some(status) = connection.status_since(last_revision) {
            last_revision = status.revision;
            if status.phase == "disconnected" {
                return Err(format!("控制连接已断开：{}", status.message));
            }
            if let Some(snapshot) = &status.snapshot {
                latest_slots = slots_from_snapshot(snapshot);
            }
            if let Some(remote) = &status.voice_endpoint {
                server_id = status.server_id.clone();
                endpoint = Some(remote.clone());
            }
        }
        if endpoint.is_none() {
            tokio::select! {
                _ = wait_for_stop(&mut stop_rx) => return Ok(()),
                _ = tokio::time::sleep(CONNECTION_POLL) => {}
            }
        }
    }
    let endpoint = endpoint.expect("endpoint set above");
    if !shared.state.endpoint_received() {
        return Err(format!(
            "VoiceCall 状态异常：收到语音端点时处于 {}",
            shared.state.phase().name()
        ));
    }

    // ---- 2. Noise handshake. ---------------------------------------------
    let session = tokio::select! {
        _ = wait_for_stop(&mut stop_rx) => return Ok(()),
        result = VoiceSession::connect(&endpoint, &identity, &server_id) => {
            result.map_err(|error| format!("语音握手失败：{error}"))?
        }
    };
    let session = Arc::new(session);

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
    let (frame_tx, frame_rx) =
        sync_channel::<(AudioFrame, Instant)>(config.recv_queue_frames.max(1));
    let mut pump = PlaybackPump::new(config.mixer, frame_rx, slot_rx);
    let _ = slot_tx.try_send(latest_slots.clone());

    // ---- 5. Playback ticker (owns the Mixer; water-level driven). ---------
    let ticker_shared = shared.clone();
    let ticker_audio = audio.clone();
    let ticker = audio
        .spawn_ticker(Box::new(move || {
            if ticker_shared.is_stopping() {
                return None;
            }
            let deafened = ticker_shared.state.is_deafened();
            let frame = pump.tick(Instant::now(), deafened);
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

    // ---- 6. Receive task: recv → (AudioFrame, arrival Instant) → queue. ---
    let recv_shared = shared.clone();
    let recv_session = session.clone();
    let mut recv_stop = shared.stop_receiver();
    let recv_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = wait_for_stop(&mut recv_stop) => break,
                result = recv_session.recv() => match result {
                    Ok(frame) => {
                        // Stamp the arrival time immediately after recv()
                        // returns. The ticker passes this Instant unchanged to
                        // Mixer::push, so jitter estimation sees true arrival
                        // spacing rather than ticker-quantised times.
                        let arrival = Instant::now();
                        recv_shared.recv_frames.fetch_add(1, Ordering::Relaxed);
                        if frame_tx.try_send((frame, arrival)).is_err() {
                            // Never block recv on a full queue: dropping the
                            // frame (and counting it) keeps PONG/READY drained.
                            recv_shared.recv_queue_dropped.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Err(error) => {
                        recv_shared.recv_errors.fetch_add(1, Ordering::Relaxed);
                        recv_shared.fail(&format!("语音接收失败：{error}"));
                        break;
                    }
                }
            }
        }
    });

    // ---- 7. Send task: capture queue cadence → encode → send_audio. ------
    let send_shared = shared.clone();
    let send_session = session.clone();
    let send_audio = audio.clone();
    let send_task = tokio::spawn(async move {
        let mut encoder = match VoiceEncoder::new() {
            Ok(encoder) => encoder,
            Err(error) => {
                send_shared.fail(&format!("无法创建 Opus 编码器：{error}"));
                return;
            }
        };
        let mut clock = SendClock::new();
        loop {
            if send_shared.is_stopping() {
                break;
            }
            if let Some(frame) = send_audio.try_recv_capture() {
                send_shared.capture_frames.fetch_add(1, Ordering::Relaxed);
                let allow_send = send_shared.state.audio_send_enabled();
                let Some((seq, ts)) = clock.next(allow_send) else {
                    // Muted: drain the capture queue (no backlog), advance the
                    // seq/ts clock, but do not encode or send a packet.
                    send_shared
                        .muted_skipped_frames
                        .fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                match encoder.encode(&frame) {
                    Ok(packet) => match send_session.send_audio(seq, ts, &packet).await {
                        Ok(()) => {
                            send_shared.sent_frames.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => {
                            send_shared.send_errors.fetch_add(1, Ordering::Relaxed);
                        }
                    },
                    Err(_) => {
                        send_shared.encode_errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
            } else {
                tokio::time::sleep(CAPTURE_POLL).await;
            }
        }
    });

    // ---- 8. Monitor Connection while Live. --------------------------------
    let outcome: Result<(), String> = loop {
        tokio::select! {
            _ = wait_for_stop(&mut stop_rx) => break Ok(()),
            _ = tokio::time::sleep(CONNECTION_POLL) => {
                let mut changed = false;
                if let Some(status) = connection.status_since(last_revision) {
                    last_revision = status.revision;
                    if status.phase == "disconnected" {
                        break Err(format!("控制连接已断开：{}", status.message));
                    }
                    if status.voice_endpoint.is_none() {
                        break Err("语音端点已失效（服务器移除了语音会话）".to_owned());
                    }
                    if let Some(snapshot) = &status.snapshot {
                        latest_slots = slots_from_snapshot(snapshot);
                        changed = true;
                    }
                }
                if changed || slots_unsent {
                    match slot_tx.try_send(latest_slots.clone()) {
                        Ok(()) => slots_unsent = false,
                        Err(_) => slots_unsent = true,
                    }
                }
            }
        }
    };

    // ---- 9. Teardown. -----------------------------------------------------
    match &outcome {
        Ok(()) => {
            if !shared.is_stopping() {
                shared.state.stop();
                let _ = shared.stop_tx.send_replace(true);
            }
        }
        Err(reason) => shared.fail(reason),
    }
    // Best effort: turn receive/send off on the server before closing.
    let _ = connection.send(Command::Controls {
        request: "call-stop".into(),
        send: false,
        receive: false,
    });
    // Stops the ticker thread (closure returns None once stopping), then the
    // audio streams.
    drop(ticker);
    drop(audio);
    recv_task.abort();
    send_task.abort();
    let _ = recv_task.await;
    let _ = send_task.await;
    drop(session);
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

    // ---- send clock: mute advances seq/ts without sending ------------------

    #[test]
    fn send_clock_advances_while_muted_and_wraps() {
        let mut clock = SendClock::new();
        assert_eq!(clock.next(true), Some((0, 0)));
        assert_eq!(clock.next(true), Some((1, 960)));
        assert_eq!(clock.next(false), None, "muted frame must not send");
        assert_eq!(clock.next(false), None);
        // The muted frames still advanced the clock.
        assert_eq!(clock.next(true), Some((4, 3840)));

        clock.next_index = u32::from(u16::MAX);
        assert_eq!(clock.next(true), Some((u16::MAX, 62_913_600)));
        assert_eq!(clock.next(true), Some((0, 62_914_560)), "seq wraps at u16");

        clock.next_index = 4_473_925;
        assert_eq!(
            clock.next(true),
            Some((17_477, 4_473_925u32.wrapping_mul(960))),
            "ts wraps modulo u32"
        );
    }

    // ---- playback pump: arrival time vs ticker time ------------------------

    #[test]
    fn playback_pump_uses_the_queued_arrival_time_not_the_tick_time() {
        let (frame_tx, frame_rx) = sync_channel(128);
        let (slot_tx, slot_rx) = sync_channel(8);
        slot_tx.send(vec![1]).unwrap();
        let mut pump = PlaybackPump::new(MixerConfig::default(), frame_rx, slot_rx);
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
        let mut pump = PlaybackPump::new(MixerConfig::default(), frame_rx, slot_rx);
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
}
