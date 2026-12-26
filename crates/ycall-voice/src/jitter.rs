//! Per-speaker jitter buffer: sequence/epoch handling, adaptive playout delay,
//! FEC/PLC concealment and resync. Pure logic: callers pass `now`/`arrival`
//! and own the [`VoiceDecoder`].

use crate::codec::{FRAME_SAMPLES, VoiceDecoder};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

pub const FRAME_MS: u32 = 20;
pub const DEFAULT_BASE_DELAY_MS: u32 = 60;
pub const DEFAULT_MIN_DELAY_MS: u32 = 60;
/// N6 default target cap (q=0.95, slow=0.999, max=120).
pub const DEFAULT_MAX_DELAY_MS: u32 = 120;
pub const DEFAULT_MAX_BUFFER_MS: u32 = 500;
pub const DEFAULT_MAX_CONCEAL: u32 = 5;
pub const DEFAULT_GAP_RESET_MS: u32 = 500;
/// Default multiplier on the EWMA arrival jitter in the target-delay formula.
pub const DEFAULT_ADAPTIVE_FACTOR: f64 = 2.0;
/// Default EWMA divisor: 1/16 is the RFC 3550 style smoothing factor
/// (~16 packets).
pub const DEFAULT_JITTER_SMOOTHING: f64 = 16.0;
/// N6 default: first 4 packets of a seq-jump speech run are warm-up.
pub const DEFAULT_WARMUP_PACKETS: u32 = 4;
/// A forward seq jump of at least this many frames marks a new speech run.
pub const DEFAULT_WARMUP_JUMP_FRAMES: u32 = 5;
/// N6 default: client-side end-of-speech grace (60 ms, 3 frames).
pub const DEFAULT_END_GRACE_MS: u32 = 60;
/// N6 default target estimator.
pub const DEFAULT_TARGET_MODE: TargetMode = TargetMode::Histogram;
pub const DEFAULT_HISTOGRAM_QUANTILE: f64 = 0.95;
/// N6 slow histogram forgetting (~14.3 s mean memory at 50 pps).
pub const DEFAULT_HISTOGRAM_SLOW_FORGETTING: f64 = 0.999;
/// Fast "spike guard" histogram forgetting (~2 s mean memory at 50 pps).
pub const DEFAULT_HISTOGRAM_FAST_FORGETTING: f64 = 0.99;
/// Below this many post-warm-up packets the histogram target falls back to
/// `base_delay_ms`.
pub const DEFAULT_HISTOGRAM_MIN_PACKETS: u32 = 100;
/// Delay histogram resolution and range: 50 bins × 20 ms = 0..1000 ms.
pub const HISTOGRAM_BUCKET_MS: u32 = 20;
pub const HISTOGRAM_BINS: usize = 50;
/// The target may use at most 3/4 of the buffer capacity (500 ms → 360 ms).
pub const TARGET_BUFFER_FRACTION_NUM: u32 = 3;
pub const TARGET_BUFFER_FRACTION_DEN: u32 = 4;

/// 4a low-energy catch-up defaults. Enabled by default (N6 + 4a); `--no-catchup`
/// / `catchup=off` restores the target-only N6 behavior.
pub const DEFAULT_CATCHUP_ENABLED: bool = true;
pub const DEFAULT_CATCHUP_TRIGGER_EXCESS_MS: u32 = 80;
pub const DEFAULT_CATCHUP_STOP_EXCESS_MS: u32 = 40;
pub const DEFAULT_CATCHUP_CONFIRM_TICKS: u32 = 1;
pub const DEFAULT_CATCHUP_COOLDOWN_MS: u32 = 200;
pub const DEFAULT_CATCHUP_LOW_ENERGY_DBFS: f32 = -40.0;
/// Soft buffer cap when catch-up is enabled: 500 + 300 = 800 ms (40 frames).
pub const DEFAULT_CATCHUP_HEADROOM_MS: u32 = 300;
pub const DEFAULT_CATCHUP_EMERGENCY_EXCESS_MS: u32 = 240;
pub const DEFAULT_CATCHUP_EMERGENCY_HOLD_MS: u32 = 1000;

/// How the playout target delay is estimated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetMode {
    /// Legacy `base + adaptive_factor × EWMA jitter`.
    Ewma,
    /// Relative-arrival-delay histogram quantile (slow + fast spike guard).
    Histogram,
}

/// 4a catch-up (state machine + low-energy frame drop, no WSOLA). Enabled by
/// default; `--no-catchup` / `catchup=off` disables it. All thresholds are
/// relative to the current target: `excess = buffered_ms - target_delay_ms`.
#[derive(Clone, Debug, PartialEq)]
pub struct CatchupConfig {
    pub enabled: bool,
    /// Start dropping when `excess >= trigger_excess_ms`.
    pub trigger_excess_ms: u32,
    /// Stop when `excess <= stop_excess_ms`.
    pub stop_excess_ms: u32,
    /// Consecutive ticks above the trigger needed before active.
    pub confirm_ticks: u32,
    pub cooldown_ms: u32,
    /// Drop decoded frames whose RMS is below this dBFS (only when active).
    pub low_energy_dbfs: f32,
    /// Extra buffer headroom above `max_buffer_ms` while catch-up is enabled;
    /// the older-drop overflow policy only applies above this soft cap.
    pub overflow_headroom_ms: u32,
    /// Emergency fallback: if excess stays above `emergency_excess_ms` for
    /// `emergency_hold_ms` with no low-energy drop, drop the oldest packets
    /// down to `target + stop_excess_ms`.
    pub emergency_enabled: bool,
    pub emergency_excess_ms: u32,
    pub emergency_hold_ms: u32,
}

impl Default for CatchupConfig {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_CATCHUP_ENABLED,
            trigger_excess_ms: DEFAULT_CATCHUP_TRIGGER_EXCESS_MS,
            stop_excess_ms: DEFAULT_CATCHUP_STOP_EXCESS_MS,
            confirm_ticks: DEFAULT_CATCHUP_CONFIRM_TICKS,
            cooldown_ms: DEFAULT_CATCHUP_COOLDOWN_MS,
            low_energy_dbfs: DEFAULT_CATCHUP_LOW_ENERGY_DBFS,
            overflow_headroom_ms: DEFAULT_CATCHUP_HEADROOM_MS,
            emergency_enabled: true,
            emergency_excess_ms: DEFAULT_CATCHUP_EMERGENCY_EXCESS_MS,
            emergency_hold_ms: DEFAULT_CATCHUP_EMERGENCY_HOLD_MS,
        }
    }
}

/// Recent `arrival - seq * 20ms` samples used for the playout anchor.
const ANCHOR_WINDOW: usize = 100;
/// A timestamp jump larger than one second starts a new speech segment.
const TS_JUMP_SAMPLES: u32 = 48_000;

#[derive(Clone, Debug, PartialEq)]
pub struct JitterConfig {
    /// Baseline delay; target = clamp(base + adaptive_factor * J, min, max).
    pub base_delay_ms: u32,
    pub min_delay_ms: u32,
    pub max_delay_ms: u32,
    /// Multiplier on the EWMA arrival jitter `J` in the target-delay formula
    /// (default 2.0; 0.0 freezes the target at `base_delay_ms`).
    pub adaptive_factor: f64,
    /// EWMA divisor for arrival jitter: `J += (deviation - J) / smoothing`
    /// (default 16.0 ≈ RFC 3550; lower reacts faster, higher is smoother).
    pub jitter_smoothing: f64,
    /// Buffer cap; the oldest packet is dropped above this.
    pub max_buffer_ms: u32,
    /// Conceal at most this many consecutive missing frames, then Silence/resync.
    pub max_conceal: u32,
    /// Arrival gap larger than this starts a new speech segment (no J sample).
    pub gap_reset_ms: u32,
    /// Packets at the start of a **seq-jump** speech run excluded from jitter
    /// estimation (0 = legacy; N0 uses 4). Arrival gaps / resync never enable
    /// warm-up: a post-stall burst has contiguous seq and must be measured.
    pub warmup_packets: u32,
    /// Seq jump (forward, in frames) that marks a new speech run (default 5).
    pub warmup_jump_frames: u32,
    /// End-of-speech heuristic: when the buffer is empty and no packet arrived
    /// for this long, end the segment without PLC/resync (0 = legacy; N0: 60).
    pub end_grace_ms: u32,
    /// Target estimator; legacy default `Ewma` (G0), N0 uses `Histogram`.
    pub target_mode: TargetMode,
    /// Quantile of the relative arrival delay histogram (N0: 0.97; try 0.95).
    pub histogram_quantile: f64,
    /// Slow histogram forgetting (N0: 0.9993).
    pub histogram_slow_forgetting: f64,
    /// Fast spike-guard histogram forgetting (N0: 0.99; 0 = disabled).
    pub histogram_fast_forgetting: f64,
    /// Cold-start threshold: below this many post-warm-up samples the target
    /// falls back to `base_delay_ms` (N0: 100).
    pub histogram_min_packets: u32,
    /// 4a catch-up; enabled by default (N6 + 4a). `--no-catchup` disables it.
    pub catchup: CatchupConfig,
}

impl Default for JitterConfig {
    fn default() -> Self {
        Self {
            base_delay_ms: DEFAULT_BASE_DELAY_MS,
            min_delay_ms: DEFAULT_MIN_DELAY_MS,
            max_delay_ms: DEFAULT_MAX_DELAY_MS,
            adaptive_factor: DEFAULT_ADAPTIVE_FACTOR,
            jitter_smoothing: DEFAULT_JITTER_SMOOTHING,
            max_buffer_ms: DEFAULT_MAX_BUFFER_MS,
            max_conceal: DEFAULT_MAX_CONCEAL,
            gap_reset_ms: DEFAULT_GAP_RESET_MS,
            warmup_packets: DEFAULT_WARMUP_PACKETS,
            warmup_jump_frames: DEFAULT_WARMUP_JUMP_FRAMES,
            end_grace_ms: DEFAULT_END_GRACE_MS,
            target_mode: DEFAULT_TARGET_MODE,
            histogram_quantile: DEFAULT_HISTOGRAM_QUANTILE,
            histogram_slow_forgetting: DEFAULT_HISTOGRAM_SLOW_FORGETTING,
            histogram_fast_forgetting: DEFAULT_HISTOGRAM_FAST_FORGETTING,
            histogram_min_packets: DEFAULT_HISTOGRAM_MIN_PACKETS,
            catchup: CatchupConfig::default(),
        }
    }
}

/// The pre-5e baseline (`G0`): EWMA target, legacy buffer, no warm-up or
/// end-grace, catch-up disabled. Kept as an explicit preset for A/B replay.
pub fn legacy_ewma_config() -> JitterConfig {
    JitterConfig {
        base_delay_ms: 60,
        min_delay_ms: 60,
        max_delay_ms: 200,
        adaptive_factor: 2.0,
        jitter_smoothing: 16.0,
        max_buffer_ms: 500,
        max_conceal: 5,
        gap_reset_ms: 500,
        warmup_packets: 0,
        warmup_jump_frames: 5,
        end_grace_ms: 0,
        target_mode: TargetMode::Ewma,
        histogram_quantile: 0.97,
        histogram_slow_forgetting: 0.9993,
        histogram_fast_forgetting: 0.99,
        histogram_min_packets: 100,
        catchup: CatchupConfig {
            enabled: false,
            ..CatchupConfig::default()
        },
    }
}

impl JitterConfig {
    /// Validate the tuning ranges accepted by the `call --jitter-*` flags and
    /// the offline replay tool. Defaults always pass.
    pub fn validate(&self) -> Result<(), String> {
        if !(20..=400).contains(&self.base_delay_ms) {
            return Err(format!(
                "抖动基础 base_delay_ms 需在 20..=400 之间（当前 {}）",
                self.base_delay_ms
            ));
        }
        if self.min_delay_ms > self.base_delay_ms {
            return Err(format!(
                "抖动下限 min_delay_ms（{}）必须 ≤ 基础 base_delay_ms（{}）；target ≥ base，只降 min 不会降低延迟",
                self.min_delay_ms, self.base_delay_ms
            ));
        }
        if self.max_delay_ms < self.base_delay_ms || self.max_delay_ms > 500 {
            return Err(format!(
                "抖动上限 max_delay_ms 需在 base..=500 之间（base {}，当前 {}）",
                self.base_delay_ms, self.max_delay_ms
            ));
        }
        if !self.adaptive_factor.is_finite() || !(0.0..=4.0).contains(&self.adaptive_factor) {
            return Err(format!(
                "自适应系数 adaptive_factor 需在 0..=4 之间（当前 {}）",
                self.adaptive_factor
            ));
        }
        if !self.jitter_smoothing.is_finite() || !(2.0..=64.0).contains(&self.jitter_smoothing) {
            return Err(format!(
                "EWMA 平滑系数 jitter_smoothing 需在 2..=64 之间（当前 {}）",
                self.jitter_smoothing
            ));
        }
        if self.warmup_packets > 32 {
            return Err(format!(
                "warmup_packets 需在 0..=32 之间（当前 {}）",
                self.warmup_packets
            ));
        }
        if !(1..=256).contains(&self.warmup_jump_frames) {
            return Err(format!(
                "warmup_jump_frames 需在 1..=256 之间（当前 {}）",
                self.warmup_jump_frames
            ));
        }
        if self.end_grace_ms > 500 {
            return Err(format!(
                "end_grace_ms 需在 0..=500 之间（当前 {}）",
                self.end_grace_ms
            ));
        }
        if !self.histogram_quantile.is_finite()
            || !(0.90..=0.995).contains(&self.histogram_quantile)
        {
            return Err(format!(
                "histogram_quantile 需在 0.90..=0.995 之间（当前 {}）",
                self.histogram_quantile
            ));
        }
        if !self.histogram_slow_forgetting.is_finite()
            || !(0.98..=1.0).contains(&self.histogram_slow_forgetting)
        {
            return Err(format!(
                "histogram_slow_forgetting 需在 0.98..=1.0 之间（当前 {}）",
                self.histogram_slow_forgetting
            ));
        }
        if !self.histogram_fast_forgetting.is_finite()
            || (self.histogram_fast_forgetting != 0.0
                && !(0.90..=1.0).contains(&self.histogram_fast_forgetting))
        {
            return Err(format!(
                "histogram_fast_forgetting 需为 0（关闭）或 0.90..=1.0（当前 {}）",
                self.histogram_fast_forgetting
            ));
        }
        if self.histogram_min_packets > 10_000 {
            return Err(format!(
                "histogram_min_packets 需在 0..=10000 之间（当前 {}）",
                self.histogram_min_packets
            ));
        }
        let catchup = &self.catchup;
        if !(20..=1000).contains(&catchup.trigger_excess_ms) {
            return Err(format!(
                "catchup.trigger_excess_ms 需在 20..=1000 之间（当前 {}）",
                catchup.trigger_excess_ms
            ));
        }
        if catchup.stop_excess_ms > catchup.trigger_excess_ms {
            return Err(format!(
                "catchup.stop_excess_ms（{}）必须 ≤ trigger_excess_ms（{}）",
                catchup.stop_excess_ms, catchup.trigger_excess_ms
            ));
        }
        if !(1..=10).contains(&catchup.confirm_ticks) {
            return Err(format!(
                "catchup.confirm_ticks 需在 1..=10 之间（当前 {}）",
                catchup.confirm_ticks
            ));
        }
        if catchup.cooldown_ms > 5000 {
            return Err(format!(
                "catchup.cooldown_ms 需在 0..=5000 之间（当前 {}）",
                catchup.cooldown_ms
            ));
        }
        if !catchup.low_energy_dbfs.is_finite()
            || !(-80.0..=-10.0).contains(&catchup.low_energy_dbfs)
        {
            return Err(format!(
                "catchup.low_energy_dbfs 需在 -80..=-10 dBFS 之间（当前 {}）",
                catchup.low_energy_dbfs
            ));
        }
        if catchup.overflow_headroom_ms > 2000
            || !catchup.overflow_headroom_ms.is_multiple_of(FRAME_MS)
        {
            return Err(format!(
                "catchup.overflow_headroom_ms 需为 20 的倍数且在 0..=2000 之间（当前 {}）",
                catchup.overflow_headroom_ms
            ));
        }
        if !(80..=2000).contains(&catchup.emergency_excess_ms) {
            return Err(format!(
                "catchup.emergency_excess_ms 需在 80..=2000 之间（当前 {}）",
                catchup.emergency_excess_ms
            ));
        }
        if !(100..=10_000).contains(&catchup.emergency_hold_ms) {
            return Err(format!(
                "catchup.emergency_hold_ms 需在 100..=10000 之间（当前 {}）",
                catchup.emergency_hold_ms
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JitterPacket {
    pub seq: u16,
    pub epoch: u16,
    pub ts: u32,
    pub opus: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JitterOutput {
    /// The packet was present and decoded normally.
    Frame([i16; FRAME_SAMPLES]),
    /// The frame was missing; PCM was recovered by in-band FEC or PLC.
    Concealed([i16; FRAME_SAMPLES]),
    /// More than `max_conceal` consecutive losses: zero output, wait for resync.
    Silence,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JitterStats {
    pub pushed: u64,
    pub played: u64,
    pub fec_recovered: u64,
    /// Consecutive-missing frames where the next packet carried LBRR and a
    /// `decode_fec` was attempted.
    pub fec_attempted: u64,
    /// LBRR was present but `decode_fec` failed; the frame fell back to PLC.
    pub fec_failed: u64,
    pub plc_frames: u64,
    pub silence_ticks: u64,
    pub duplicates: u64,
    pub late: u64,
    pub overflow_dropped: u64,
    pub decode_errors: u64,
    pub resyncs: u64,
    pub new_segments: u64,
    pub epoch_switches: u64,
    /// PLC frames while the buffer was empty at the frontier (legacy segment
    /// tail, 5 per speech end). With end_grace they are suppressed.
    pub plc_tail_frames: u64,
    /// PLC frames while later packets of the same seq-contiguous run exist.
    pub plc_mid_frames: u64,
    /// Packets at a seq-jump speech start excluded from jitter estimation.
    pub warmup_skipped: u64,
    /// Of the warm-up packets: those counted late.
    pub warmup_late: u64,
    /// Of the warm-up packets: relative delay > 100 ms.
    pub warmup_delay_over_100ms: u64,
    /// Union: late OR delay > 100 ms among warm-up packets.
    pub warmup_flagged: u64,
    /// end_grace_ms ended a speech tail (no PLC/resync).
    pub speech_ends: u64,
    /// A seq-contiguous packet arrived after an end_grace end (same run).
    pub end_grace_resumes: u64,
    /// 4a catch-up: Idle → Active transitions.
    pub catchup_activations: u64,
    /// 4a low-energy frames dropped and replaced by the next already-due frame.
    pub catchup_dropped_frames: u64,
    /// 4a emergency fallback: oldest-drop episodes (excess > threshold for the
    /// hold time with no low-energy drop available).
    pub catchup_emergency_events: u64,
    /// Packets dropped by the emergency oldest-drop fallback.
    pub catchup_emergency_dropped_frames: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CatchupState {
    Idle,
    Active,
    Cooldown,
}

#[derive(Clone, Copy, Debug, Default)]
struct CatchupDecision {
    allow_low_energy_drop: bool,
    emergency_drop: bool,
}

/// A warm-up packet kept until the post-warm-up anchor is known: delay > 100 ms
/// is evaluated dynamically as the sliding-min anchor settles (or drops), then
/// counted once per packet.
#[derive(Clone, Copy, Debug)]
struct WarmupRecord {
    arrival_ms: i64,
    rel: i64,
    late: bool,
    delay_counted: bool,
    flagged_counted: bool,
}

/// 20 ms relative-arrival-delay histogram. Weights are unnormalized: every
/// accepted packet decays all bins by `forgetting` and adds 1 to its bin, so
/// `total` is the effective sample mass and quantiles are `q × total`.
#[derive(Clone, Debug)]
struct DelayHistogram {
    weights: [f64; HISTOGRAM_BINS],
    total: f64,
}

impl DelayHistogram {
    fn new() -> Self {
        Self {
            weights: [0.0; HISTOGRAM_BINS],
            total: 0.0,
        }
    }

    fn update(&mut self, delay_ms: f64, forgetting: f64) {
        let lambda = forgetting.clamp(0.0, 1.0);
        if lambda < 1.0 {
            for weight in &mut self.weights {
                *weight *= lambda;
            }
            self.total *= lambda;
        }
        let delay = delay_ms.max(0.0);
        let bin =
            ((delay / f64::from(HISTOGRAM_BUCKET_MS)).floor() as usize).min(HISTOGRAM_BINS - 1);
        self.weights[bin] += 1.0;
        self.total += 1.0;
    }

    /// Upper edge (multiple of 20 ms) of the first bin where the cumulative
    /// weight reaches `quantile`; conservative (ceil) rather than bin centre.
    fn quantile_upper_ms(&self, quantile: f64) -> Option<u32> {
        if self.total <= 0.0 {
            return None;
        }
        let threshold = quantile.clamp(0.0, 1.0) * self.total;
        let mut cumulative = 0.0;
        for (index, weight) in self.weights.iter().enumerate() {
            cumulative += weight;
            if cumulative >= threshold {
                return Some(((index as u32) + 1) * HISTOGRAM_BUCKET_MS);
            }
        }
        Some((HISTOGRAM_BINS as u32) * HISTOGRAM_BUCKET_MS)
    }
}

pub struct JitterBuffer {
    config: JitterConfig,
    epoch: Option<u16>,
    /// Sequence of the first packet of the current segment; `rel_ext` is
    /// relative to it, so replay/sequence wrap is handled by u16 wrapping.
    base_seq: u16,
    /// Arrival of the packet that began the current segment (time reference).
    origin: Instant,
    /// Next sequence (relative) to play.
    next_rel: i64,
    /// Buffered packets keyed by relative extended sequence.
    packets: BTreeMap<i64, JitterPacket>,
    /// `(arrival_ms, rel_seq)` samples for the sliding playout anchor.
    samples: VecDeque<(i64, i64)>,
    jitter_ms: f64,
    slow_histogram: DelayHistogram,
    fast_histogram: DelayHistogram,
    /// Post-warm-up packets fed into the delay histograms (cold-start gate).
    histogram_samples: u64,
    /// Previous packet in arrival order: `(arrival, rel_seq)` for the EWMA.
    last_arrival: Option<(Instant, i64)>,
    /// Previous packet in arrival order: `(arrival, ts)` for gap detection.
    last_packet: Option<(Instant, u32)>,
    consecutive_missing: u32,
    started: bool,
    resync: bool,
    /// Last forward seq baseline for seq-jump speech-start detection.
    last_seq_seen: Option<u16>,
    /// Remaining warm-up packets of the current seq-jump speech run.
    warmup_remaining: u32,
    /// Pending warm-up packets until the post-warm-up anchor is known; delay >
    /// 100 ms / flagged statistics are evaluated dynamically and counted once.
    warmup_records: Vec<WarmupRecord>,
    /// end_grace_ms ended the current speech tail; a contiguous arrival resumes.
    ended: bool,
    /// 4a catch-up state machine + timers (all reset per segment).
    catchup_state: CatchupState,
    catchup_above_ticks: u32,
    catchup_cooldown_until: Option<Instant>,
    catchup_high_excess_since: Option<Instant>,
    stats: JitterStats,
}

impl JitterBuffer {
    pub fn new() -> Self {
        Self::with_config(JitterConfig::default())
    }

    pub fn with_config(config: JitterConfig) -> Self {
        Self {
            config,
            epoch: None,
            base_seq: 0,
            origin: Instant::now(),
            next_rel: 0,
            packets: BTreeMap::new(),
            samples: VecDeque::new(),
            jitter_ms: 0.0,
            slow_histogram: DelayHistogram::new(),
            fast_histogram: DelayHistogram::new(),
            histogram_samples: 0,
            last_arrival: None,
            last_packet: None,
            consecutive_missing: 0,
            started: false,
            resync: false,
            last_seq_seen: None,
            warmup_remaining: 0,
            warmup_records: Vec::new(),
            ended: false,
            catchup_state: CatchupState::Idle,
            catchup_above_ticks: 0,
            catchup_cooldown_until: None,
            catchup_high_excess_since: None,
            stats: JitterStats::default(),
        }
    }

    pub fn stats(&self) -> &JitterStats {
        &self.stats
    }

    pub fn current_epoch(&self) -> Option<u16> {
        self.epoch
    }

    pub fn buffered_packets(&self) -> usize {
        self.packets.len()
    }

    /// Current EWMA arrival jitter estimate in milliseconds.
    pub fn jitter_ms(&self) -> f64 {
        self.jitter_ms
    }

    /// Sliding-min `arrival_ms - seq * 20ms` anchor (milliseconds relative to
    /// the segment origin). The most recent window is used, not just packet 0.
    pub fn anchor_ms(&self) -> i64 {
        self.samples
            .iter()
            .map(|(arrival_ms, rel)| arrival_ms - rel * i64::from(FRAME_MS))
            .min()
            .unwrap_or(0)
    }

    /// Current playout target in milliseconds.
    ///
    /// * `Ewma` (legacy): `clamp(base + adaptive_factor × J, min, max)`, rounded
    ///   to whole 20 ms frames.
    /// * `Histogram` (N0): slow/fast 20 ms relative-arrival-delay histogram
    ///   quantile, clamped to `[min_delay_ms, min(max_delay_ms, 75% buffer)]`;
    ///   below `histogram_min_packets` samples it falls back to `base_delay_ms`.
    pub fn target_delay_ms(&self) -> u32 {
        match self.config.target_mode {
            TargetMode::Ewma => self.ewma_target_delay_ms(),
            TargetMode::Histogram => self.histogram_target_delay_ms(),
        }
    }

    fn ewma_target_delay_ms(&self) -> u32 {
        let raw = self.config.base_delay_ms as f64 + self.config.adaptive_factor * self.jitter_ms;
        let clamped = raw.clamp(
            self.config.min_delay_ms as f64,
            self.config.max_delay_ms as f64,
        );
        let rounded = (clamped / f64::from(FRAME_MS)).round() as u32 * FRAME_MS;
        rounded.clamp(self.config.min_delay_ms, self.config.max_delay_ms)
    }

    fn histogram_upper_bound_ms(&self) -> u32 {
        let cap_ms = (self.config.max_buffer_ms / FRAME_MS * TARGET_BUFFER_FRACTION_NUM
            / TARGET_BUFFER_FRACTION_DEN)
            * FRAME_MS;
        self.config
            .max_delay_ms
            .min(cap_ms)
            .max(self.config.min_delay_ms)
    }

    fn histogram_target_delay_ms(&self) -> u32 {
        let base = self.config.base_delay_ms;
        if self.histogram_samples < u64::from(self.config.histogram_min_packets) {
            return base.clamp(self.config.min_delay_ms, self.histogram_upper_bound_ms());
        }
        let quantile = self.config.histogram_quantile;
        let slow = self
            .slow_histogram
            .quantile_upper_ms(quantile)
            .unwrap_or(base);
        let fast = if self.config.histogram_fast_forgetting > 0.0 {
            self.fast_histogram.quantile_upper_ms(quantile).unwrap_or(0)
        } else {
            0
        };
        slow.max(fast)
            .clamp(self.config.min_delay_ms, self.histogram_upper_bound_ms())
    }

    fn record_histogram(&mut self, delay_ms: i64) {
        let delay = delay_ms.max(0) as f64;
        self.slow_histogram
            .update(delay, self.config.histogram_slow_forgetting);
        if self.config.histogram_fast_forgetting > 0.0 {
            self.fast_histogram
                .update(delay, self.config.histogram_fast_forgetting);
        }
        self.histogram_samples += 1;
    }

    fn effective_max_buffer_frames(&self) -> usize {
        let base = (self.config.max_buffer_ms / FRAME_MS).max(1) as usize;
        if self.config.catchup.enabled {
            base + (self.config.catchup.overflow_headroom_ms / FRAME_MS) as usize
        } else {
            base
        }
    }

    fn frame_rms(pcm: &[i16; FRAME_SAMPLES]) -> f64 {
        let sum: f64 = pcm.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        (sum / FRAME_SAMPLES as f64).sqrt()
    }

    fn low_energy_rms_limit(dbfs: f32) -> f64 {
        32768.0 * 10f64.powf(f64::from(dbfs) / 20.0)
    }

    /// Due time of the next expected frame relative to `now` (<= 0 means the
    /// next frame is already due and may be played immediately after a drop).
    fn next_due_in_ms(&self, now: Instant) -> i64 {
        let target_ms = i64::from(self.target_delay_ms());
        let due_ms = self.anchor_ms() + target_ms + self.next_rel * i64::from(FRAME_MS);
        let now_ms = now.saturating_duration_since(self.origin).as_millis() as i64;
        due_ms - now_ms
    }

    /// 4a state machine for one tick. `excess = buffered_ms - target_delay_ms`.
    /// Emergency fallback has priority over low-energy catch-up.
    fn catchup_before_tick(&mut self, now: Instant, target_ms: u32) -> CatchupDecision {
        let config = self.config.catchup.clone();
        if !config.enabled {
            return CatchupDecision::default();
        }
        let buffered_ms = (self.packets.len() as u32).saturating_mul(FRAME_MS);
        let excess_ms = buffered_ms.saturating_sub(target_ms);

        if let Some(until) = self.catchup_cooldown_until
            && now >= until
        {
            self.catchup_cooldown_until = None;
            if self.catchup_state == CatchupState::Cooldown {
                self.catchup_state = CatchupState::Idle;
            }
        }

        // Emergency fallback: excess > 240 ms for > 1 s with no low-energy drop.
        if config.emergency_enabled && excess_ms > config.emergency_excess_ms {
            match self.catchup_high_excess_since {
                None => self.catchup_high_excess_since = Some(now),
                Some(since)
                    if now.saturating_duration_since(since)
                        >= Duration::from_millis(u64::from(config.emergency_hold_ms)) =>
                {
                    self.catchup_high_excess_since = None;
                    self.catchup_state = CatchupState::Cooldown;
                    self.catchup_above_ticks = 0;
                    self.catchup_cooldown_until =
                        Some(now + Duration::from_millis(u64::from(config.cooldown_ms)));
                    return CatchupDecision {
                        allow_low_energy_drop: false,
                        emergency_drop: true,
                    };
                }
                Some(_) => {}
            }
        } else {
            self.catchup_high_excess_since = None;
        }

        match self.catchup_state {
            CatchupState::Idle => {
                if excess_ms >= config.trigger_excess_ms {
                    self.catchup_above_ticks += 1;
                    if self.catchup_above_ticks >= config.confirm_ticks.max(1) {
                        self.catchup_above_ticks = 0;
                        self.catchup_state = CatchupState::Active;
                        self.stats.catchup_activations += 1;
                        CatchupDecision {
                            allow_low_energy_drop: true,
                            emergency_drop: false,
                        }
                    } else {
                        CatchupDecision::default()
                    }
                } else {
                    self.catchup_above_ticks = 0;
                    CatchupDecision::default()
                }
            }
            CatchupState::Active => {
                if excess_ms <= config.stop_excess_ms {
                    self.catchup_state = CatchupState::Cooldown;
                    self.catchup_above_ticks = 0;
                    self.catchup_cooldown_until =
                        Some(now + Duration::from_millis(u64::from(config.cooldown_ms)));
                    CatchupDecision::default()
                } else {
                    CatchupDecision {
                        allow_low_energy_drop: true,
                        emergency_drop: false,
                    }
                }
            }
            CatchupState::Cooldown => CatchupDecision::default(),
        }
    }

    fn catchup_note_low_energy_drop(&mut self, now: Instant) {
        // Any low-energy drop restarts the "no droppable frame" emergency timer.
        self.catchup_high_excess_since = Some(now);
    }

    /// Emergency fallback: drop the oldest queued packets until the buffer is
    /// back near the target (`target + stop_excess_ms`). Dropped packets that
    /// are the next expected frame advance `next_rel` (skip, no PLC burst).
    fn drop_oldest_for_emergency(&mut self, target_ms: u32, stop_ms: u32) -> u64 {
        let keep = ((target_ms / FRAME_MS) as usize) + stop_ms.div_ceil(FRAME_MS) as usize;
        let mut dropped = 0u64;
        while self.packets.len() > keep {
            let Some(oldest) = self.packets.keys().next().copied() else {
                break;
            };
            self.packets.remove(&oldest);
            dropped += 1;
            if oldest == self.next_rel {
                self.next_rel += 1;
            }
        }
        dropped
    }

    fn rel_ext(&self, seq: u16) -> i64 {
        // Unwrap relative to the next expected sequence instead of the first
        // packet: an i16 difference from the first packet would wrap after
        // 32767 frames (~11 minutes) and turn valid packets into "late" ones.
        let expected_seq = self.base_seq.wrapping_add(self.next_rel as u16);
        self.next_rel + i64::from(seq.wrapping_sub(expected_seq) as i16)
    }

    /// Clear all playout state and anchor the segment at `packet.seq`.
    fn begin(&mut self, epoch: u16, seq: u16, arrival: Instant) {
        self.epoch = Some(epoch);
        self.base_seq = seq;
        self.origin = arrival;
        self.next_rel = 0;
        self.packets.clear();
        self.samples.clear();
        self.jitter_ms = 0.0;
        self.last_arrival = None;
        self.last_packet = None;
        self.consecutive_missing = 0;
        self.started = false;
        self.resync = false;
        self.ended = false;
        self.catchup_state = CatchupState::Idle;
        self.catchup_above_ticks = 0;
        self.catchup_cooldown_until = None;
        self.catchup_high_excess_since = None;
    }

    fn is_new_speech_segment(&self, arrival: Instant, ts: u32) -> bool {
        let Some((last_arrival, last_ts)) = self.last_packet else {
            return false;
        };
        if arrival.saturating_duration_since(last_arrival)
            > Duration::from_millis(u64::from(self.config.gap_reset_ms))
        {
            return true;
        }
        let ts_delta = ts.wrapping_sub(last_ts) as i32;
        ts_delta.unsigned_abs() > TS_JUMP_SAMPLES
    }

    /// Re-evaluate pending warm-up packets against the current anchor. A
    /// record is counted once for delay > 100 ms and once for the union
    /// (late OR delay > 100 ms); `warmup_late` itself is counted at arrival.
    fn update_warmup_records(&mut self) {
        if self.warmup_records.is_empty() {
            return;
        }
        let baseline = self.anchor_ms();
        for record in &mut self.warmup_records {
            let delay_ms = record.arrival_ms - baseline - record.rel * i64::from(FRAME_MS);
            if delay_ms > 100 && !record.delay_counted {
                record.delay_counted = true;
                self.stats.warmup_delay_over_100ms += 1;
            }
            if (record.late || record.delay_counted) && !record.flagged_counted {
                record.flagged_counted = true;
                self.stats.warmup_flagged += 1;
            }
        }
    }

    /// Evaluate the previous run's pending warm-up records once more, then
    /// forget them (called before a new seq-jump speech run / epoch switch).
    fn flush_warmup_records(&mut self) {
        self.update_warmup_records();
        self.warmup_records.clear();
    }

    pub fn push(&mut self, packet: JitterPacket, arrival: Instant) {
        self.stats.pushed += 1;

        // --- speech-run detection by a forward seq jump, NOT by arrival gap or
        // resync: a post-stall burst has contiguous seq and must be measured,
        // while a real speech start after VAD silence has a seq jump. ---
        let epoch_changed = self.epoch.is_some_and(|epoch| epoch != packet.epoch);
        if epoch_changed {
            self.flush_warmup_records();
            self.last_seq_seen = None;
            self.warmup_remaining = 0;
        }
        let seq_delta = self.last_seq_seen.map(|last| {
            let raw = packet.seq.wrapping_sub(last);
            if raw < 0x8000 {
                i32::from(raw)
            } else {
                i32::from(raw) - 0x1_0000
            }
        });
        let seq_jump = !epoch_changed
            && seq_delta.is_some_and(|delta| delta >= self.config.warmup_jump_frames as i32);
        let warmup_enabled = self.config.warmup_packets > 0;
        let seq_jump_start = seq_jump && warmup_enabled;
        if self.last_seq_seen.is_none() || seq_delta.is_some_and(|delta| delta >= 0) {
            self.last_seq_seen = Some(packet.seq);
        }
        let was_ended = self.ended;

        let mut old_new_segment = false;
        let restart = match self.epoch {
            None => true,
            Some(_) if epoch_changed => {
                self.stats.epoch_switches += 1;
                true
            }
            Some(_) if self.resync => true,
            // After end_grace: a contiguous seq resumes the SAME speech run (no
            // new segment / no warm-up); only a seq jump starts a new one.
            Some(_) if was_ended => seq_jump,
            Some(_) => {
                if self.is_new_speech_segment(arrival, packet.ts) {
                    old_new_segment = true;
                    true
                } else {
                    seq_jump_start
                }
            }
        };
        if seq_jump_start {
            // Settle the previous run's warm-up statistics against its own
            // anchor before begin() clears the anchor window.
            self.flush_warmup_records();
        }
        if restart {
            if old_new_segment {
                self.stats.new_segments += 1;
            }
            self.begin(packet.epoch, packet.seq, arrival);
        }
        if seq_jump_start {
            self.warmup_remaining = self.config.warmup_packets;
        }

        let rel = self.rel_ext(packet.seq);
        if self.packets.contains_key(&rel) {
            self.stats.duplicates += 1;
            return;
        }
        let late = self.started && rel < self.next_rel;
        if late {
            self.stats.late += 1;
        }
        if !self.started && rel < self.next_rel {
            // A lower sequence arrived before playout started (reordering
            // across the first packet); move the start backwards.
            self.next_rel = rel;
        }

        // --- seq-jump warm-up: exclude the first packets from jitter estimation
        // (EWMA + delay histogram), but still play them and keep anchor samples. ---
        let is_warmup = if self.warmup_remaining > 0 {
            self.warmup_remaining -= 1;
            true
        } else {
            false
        };
        if is_warmup {
            self.stats.warmup_skipped += 1;
            if late {
                self.stats.warmup_late += 1;
            }
            let arrival_ms = arrival.saturating_duration_since(self.origin).as_millis() as i64;
            self.warmup_records.push(WarmupRecord {
                arrival_ms,
                rel,
                late,
                delay_counted: false,
                flagged_counted: false,
            });
        }
        if !is_warmup && self.config.target_mode == TargetMode::Histogram {
            // Relative arrival delay = how much later than the earliest feasible
            // playout slot (anchor + rel*20) the packet arrived. Use the anchor
            // including this packet (a new minimum is the reference, delay 0);
            // late packets use the current anchor and are included too: they are
            // evidence the target is too low.
            let arrival_ms = arrival.saturating_duration_since(self.origin).as_millis() as i64;
            let candidate = arrival_ms - rel * i64::from(FRAME_MS);
            let anchor = if late {
                self.anchor_ms()
            } else {
                self.anchor_ms().min(candidate)
            };
            self.record_histogram(candidate - anchor);
        }

        if !is_warmup && let Some((prev_arrival, prev_rel)) = self.last_arrival {
            let delta_arrival_ms = arrival
                .saturating_duration_since(prev_arrival)
                .as_secs_f64()
                * 1000.0;
            let expected_ms = (rel - prev_rel) as f64 * f64::from(FRAME_MS);
            let deviation = (delta_arrival_ms - expected_ms).abs();
            self.jitter_ms += (deviation - self.jitter_ms) / self.config.jitter_smoothing.max(1.0);
        }
        self.last_arrival = Some((arrival, rel));

        let resumed_same_run = was_ended && !restart;
        if resumed_same_run && !late {
            self.ended = false;
            self.stats.end_grace_resumes += 1;
        }
        if late {
            self.update_warmup_records();
            // Still evidence of arrival jitter, but it can no longer be played.
            return;
        }
        self.last_packet = Some((arrival, packet.ts));
        let arrival_ms = arrival.saturating_duration_since(self.origin).as_millis() as i64;
        self.samples.push_back((arrival_ms, rel));
        while self.samples.len() > ANCHOR_WINDOW {
            self.samples.pop_front();
        }

        self.packets.insert(rel, packet);
        let max_frames = self.effective_max_buffer_frames();
        while self.packets.len() > max_frames {
            if let Some(oldest) = self.packets.keys().next().copied() {
                self.packets.remove(&oldest);
                self.stats.overflow_dropped += 1;
            }
        }
        self.update_warmup_records();
    }

    fn conceal(&mut self, decoder: &mut VoiceDecoder, tail: bool) -> JitterOutput {
        self.consecutive_missing += 1;
        if self.consecutive_missing > self.config.max_conceal {
            self.resync = true;
            self.stats.resyncs += 1;
            self.stats.silence_ticks += 1;
            return JitterOutput::Silence;
        }
        let next = self
            .packets
            .get(&(self.next_rel + 1))
            .filter(|packet| Some(packet.epoch) == self.epoch)
            .map(|packet| packet.opus.clone());
        if let Some(next) = next {
            // Only count/attempt FEC when the next packet is from this epoch,
            // carries LBRR, and is actually adjacent; otherwise decode_fec
            // would just behave like PLC and falsely report FEC counts.
            if opus_codec::packet_has_lbrr(&next).unwrap_or(false) {
                self.stats.fec_attempted += 1;
                match decoder.decode_fec(&next) {
                    Ok(pcm) => {
                        self.stats.fec_recovered += 1;
                        return JitterOutput::Concealed(pcm);
                    }
                    Err(_) => {
                        self.stats.fec_failed += 1;
                    }
                }
            }
        }
        match decoder.decode(None) {
            Ok(pcm) => {
                self.stats.plc_frames += 1;
                if tail {
                    self.stats.plc_tail_frames += 1;
                } else {
                    self.stats.plc_mid_frames += 1;
                }
                JitterOutput::Concealed(pcm)
            }
            Err(_) => {
                self.stats.decode_errors += 1;
                self.stats.silence_ticks += 1;
                JitterOutput::Silence
            }
        }
    }

    /// Advance by one 20 ms slot. When `catchup.enabled`, this wraps the core
    /// tick with the 4a state machine: low-energy frames can be dropped when
    /// the next frame is already due, and the emergency fallback can drop the
    /// oldest packets after sustained excess with no low-energy drop available.
    pub fn tick(&mut self, now: Instant, decoder: &mut VoiceDecoder) -> JitterOutput {
        if !self.config.catchup.enabled {
            return self.tick_core(now, decoder);
        }
        if self.epoch.is_none() || self.resync {
            return self.tick_core(now, decoder);
        }
        let target_ms = self.target_delay_ms();
        let decision = self.catchup_before_tick(now, target_ms);
        if decision.emergency_drop {
            let dropped =
                self.drop_oldest_for_emergency(target_ms, self.config.catchup.stop_excess_ms);
            if dropped > 0 {
                self.stats.catchup_emergency_events += 1;
                self.stats.catchup_emergency_dropped_frames += dropped;
            }
        }
        let first = self.tick_core(now, decoder);
        if decision.allow_low_energy_drop
            && let JitterOutput::Frame(pcm) = &first
            && Self::frame_rms(pcm)
                < Self::low_energy_rms_limit(self.config.catchup.low_energy_dbfs)
            && self.packets.contains_key(&self.next_rel)
            && self.next_due_in_ms(now) <= 0
        {
            // Drop the low-energy frame and play the next (already due) frame
            // in the same tick: consume 2 frames, emit 1. `played` counts only
            // frames actually emitted; the drop is reported separately.
            self.stats.played = self.stats.played.saturating_sub(1);
            self.stats.catchup_dropped_frames += 1;
            self.catchup_note_low_energy_drop(now);
            return self.tick_core(now, decoder);
        }
        first
    }

    /// Core single-slot tick (legacy / N6 behavior; no catch-up).
    fn tick_core(&mut self, now: Instant, decoder: &mut VoiceDecoder) -> JitterOutput {
        if self.epoch.is_none() || self.resync {
            self.stats.silence_ticks += 1;
            return JitterOutput::Silence;
        }
        let target_ms = i64::from(self.target_delay_ms());
        let due_ms = self.anchor_ms() + target_ms + self.next_rel * i64::from(FRAME_MS);
        let now_ms = now.saturating_duration_since(self.origin).as_millis() as i64;
        if now_ms < due_ms {
            self.stats.silence_ticks += 1;
            return JitterOutput::Silence;
        }

        if let Some(packet) = self.packets.remove(&self.next_rel) {
            let output = match decoder.decode(Some(&packet.opus)) {
                Ok(pcm) => {
                    self.stats.played += 1;
                    self.consecutive_missing = 0;
                    JitterOutput::Frame(pcm)
                }
                Err(_) => {
                    self.stats.decode_errors += 1;
                    self.conceal(decoder, false)
                }
            };
            self.next_rel += 1;
            self.started = true;
            return output;
        }

        if self.ended {
            self.stats.silence_ticks += 1;
            return JitterOutput::Silence;
        }
        if self.config.end_grace_ms > 0 && self.packets.is_empty() {
            // Frontier with no queued later packets: wait silently for a short
            // grace; if no packet arrives, end the speech tail WITHOUT the
            // legacy 5-frame PLC + resync tail. `next_rel` must not advance so
            // a contiguous packet arriving after the end can resume this run.
            let quiet = self.last_arrival.is_none_or(|(at, _)| {
                now.saturating_duration_since(at)
                    >= Duration::from_millis(u64::from(self.config.end_grace_ms))
            });
            if quiet {
                self.ended = true;
                self.stats.speech_ends += 1;
            }
            self.stats.silence_ticks += 1;
            return JitterOutput::Silence;
        }

        // Internal loss (later packets exist) with end_grace on, or any
        // frontier loss in legacy mode (end_grace_ms == 0): conceal as before.
        let tail = self.packets.is_empty();
        let output = self.conceal(decoder, tail);
        self.next_rel += 1;
        self.started = true;
        output
    }
}

impl Default for JitterBuffer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::VoiceEncoder;

    fn legacy() -> JitterConfig {
        crate::jitter::legacy_ewma_config()
    }

    fn new_legacy() -> JitterBuffer {
        JitterBuffer::with_config(legacy())
    }

    fn speech_signal(frames: usize) -> Vec<i16> {
        (0..frames * FRAME_SAMPLES)
            .map(|i| {
                let t = i as f64 / 48_000.0;
                let sample = 13_000.0 * (2.0 * std::f64::consts::PI * 210.0 * t).sin();
                let envelope = if t.rem_euclid(0.25) < 0.20 { 1.0 } else { 0.05 };
                (sample * envelope).round() as i16
            })
            .collect()
    }

    fn sweep_signal(frames: usize) -> Vec<i16> {
        let mut out = Vec::with_capacity(frames * FRAME_SAMPLES);
        let mut phase = 0.0f64;
        for frame in 0..frames {
            for k in 0..FRAME_SAMPLES {
                let progress = (frame * FRAME_SAMPLES + k) as f64 / (frames * FRAME_SAMPLES) as f64;
                let hz = 220.0 + (900.0 - 220.0) * progress;
                phase += 2.0 * std::f64::consts::PI * hz / 48_000.0;
                out.push((12_000.0 * phase.sin()).round() as i16);
            }
        }
        out
    }

    fn encode_with(encoder: &mut VoiceEncoder, signal: &[i16]) -> Vec<Vec<u8>> {
        signal
            .chunks_exact(FRAME_SAMPLES)
            .map(|chunk| encoder.encode(chunk.try_into().unwrap()).unwrap())
            .collect()
    }

    fn encode_plain(signal: &[i16]) -> Vec<Vec<u8>> {
        encode_with(&mut VoiceEncoder::new().unwrap(), signal)
    }

    fn encode_fec(signal: &[i16], loss_percent: i32) -> Vec<Vec<u8>> {
        let mut encoder = VoiceEncoder::new().unwrap();
        encoder.set_inband_fec(true).unwrap();
        encoder.set_packet_loss_perc(loss_percent).unwrap();
        encoder.set_voice_signal(true).unwrap();
        encode_with(&mut encoder, signal)
    }

    fn packet(seq: u16, epoch: u16, ts: u32, bytes: &[u8]) -> JitterPacket {
        JitterPacket {
            seq,
            epoch,
            ts,
            opus: bytes.to_vec(),
        }
    }

    fn reference_decode(packets: &[Vec<u8>]) -> Vec<[i16; FRAME_SAMPLES]> {
        let mut decoder = VoiceDecoder::new().unwrap();
        packets
            .iter()
            .map(|packet| decoder.decode(Some(packet)).unwrap())
            .collect()
    }

    fn drive(
        jitter: &mut JitterBuffer,
        decoder: &mut VoiceDecoder,
        base: Instant,
        mut events: Vec<(u64, JitterPacket)>,
        until_ms: u64,
    ) -> Vec<JitterOutput> {
        events.sort_by_key(|(at, _)| *at);
        let mut outputs = Vec::new();
        let mut next = 0usize;
        let mut t = 0u64;
        while t <= until_ms {
            while next < events.len() && events[next].0 <= t {
                jitter.push(
                    events[next].1.clone(),
                    base + Duration::from_millis(events[next].0),
                );
                next += 1;
            }
            outputs.push(jitter.tick(base + Duration::from_millis(t), decoder));
            t += 20;
        }
        outputs
    }

    fn frames(outputs: &[JitterOutput]) -> Vec<[i16; FRAME_SAMPLES]> {
        outputs
            .iter()
            .filter_map(|output| match output {
                JitterOutput::Frame(pcm) => Some(*pcm),
                _ => None,
            })
            .collect()
    }

    fn non_silent_pattern(outputs: &[JitterOutput]) -> String {
        outputs
            .iter()
            .filter_map(|output| match output {
                JitterOutput::Frame(_) => Some('F'),
                JitterOutput::Concealed(_) => Some('C'),
                JitterOutput::Silence => None,
            })
            .collect()
    }

    #[test]
    fn reordered_and_duplicate_packets_are_played_once_in_sequence() {
        let encoded = encode_plain(&sweep_signal(6));
        let expected = reference_decode(&encoded);
        let base = Instant::now();
        let mut jitter = new_legacy();
        let mut decoder = VoiceDecoder::new().unwrap();
        let events = vec![
            (0u64, packet(0, 0, 0, &encoded[0])),
            (20, packet(1, 0, 960, &encoded[1])),
            (45, packet(3, 0, 3 * 960, &encoded[3])),
            (50, packet(2, 0, 2 * 960, &encoded[2])),
            (60, packet(2, 0, 2 * 960, &encoded[2])), // duplicate
            (80, packet(4, 0, 4 * 960, &encoded[4])),
            (100, packet(5, 0, 5 * 960, &encoded[5])),
        ];
        let outputs = drive(&mut jitter, &mut decoder, base, events, 160);
        assert_eq!(non_silent_pattern(&outputs), "FFFFFF");
        assert_eq!(frames(&outputs), expected);
        assert_eq!(jitter.stats().duplicates, 1);
        assert_eq!(jitter.stats().late, 0);
    }

    #[test]
    fn single_loss_uses_fec_from_the_next_packet() {
        let encoded = encode_fec(&speech_signal(12), 15);
        let base = Instant::now();
        let mut jitter = new_legacy();
        let mut decoder = VoiceDecoder::new().unwrap();
        let mut events = Vec::new();
        for (i, bytes) in encoded.iter().enumerate() {
            if i == 8 {
                continue;
            }
            events.push((i as u64 * 20, packet(i as u16, 0, i as u32 * 960, bytes)));
        }
        let outputs = drive(&mut jitter, &mut decoder, base, events, 280);
        assert_eq!(non_silent_pattern(&outputs), "FFFFFFFFCFFF");
        assert_eq!(jitter.stats().fec_recovered, 1);
        assert_eq!(jitter.stats().fec_attempted, 1);
        assert_eq!(jitter.stats().fec_failed, 0);
        assert_eq!(jitter.stats().plc_frames, 0);
    }

    #[test]
    fn double_loss_uses_plc_then_fec_from_the_next_packet() {
        let encoded = encode_fec(&speech_signal(12), 20);
        let base = Instant::now();
        let mut jitter = new_legacy();
        let mut decoder = VoiceDecoder::new().unwrap();
        let mut events = Vec::new();
        for (i, bytes) in encoded.iter().enumerate() {
            if i == 8 || i == 9 {
                continue;
            }
            events.push((i as u64 * 20, packet(i as u16, 0, i as u32 * 960, bytes)));
        }
        let outputs = drive(&mut jitter, &mut decoder, base, events, 280);
        assert_eq!(non_silent_pattern(&outputs), "FFFFFFFFCCFF");
        assert_eq!(jitter.stats().plc_frames, 1);
        assert_eq!(jitter.stats().fec_recovered, 1);
        assert_eq!(jitter.stats().fec_attempted, 1);
        assert_eq!(jitter.stats().fec_failed, 0);
    }

    #[test]
    fn ten_consecutive_losses_conceal_five_then_silence_and_resync() {
        let encoded = encode_fec(&speech_signal(18), 20);
        let base = Instant::now();
        let mut jitter = new_legacy();
        let mut decoder = VoiceDecoder::new().unwrap();
        let mut events = Vec::new();
        for (i, bytes) in encoded.iter().enumerate() {
            if (4..14).contains(&i) {
                continue; // seq 4..=13 lost
            }
            events.push((i as u64 * 20, packet(i as u16, 0, i as u32 * 960, bytes)));
        }
        let outputs = drive(&mut jitter, &mut decoder, base, events, 400);
        assert_eq!(non_silent_pattern(&outputs), "FFFFCCCCCFFFF");
        assert_eq!(jitter.stats().plc_frames, 5);
        assert_eq!(jitter.stats().fec_recovered, 0);
        assert_eq!(jitter.stats().fec_attempted, 0);
        assert_eq!(jitter.stats().fec_failed, 0);
        assert_eq!(jitter.stats().resyncs, 1);
        assert!(outputs.contains(&JitterOutput::Silence));
    }

    #[test]
    fn default_n6_catchup_single_and_double_loss_use_fec() {
        for (lost, expect_plc) in [(vec![8usize], 0u64), (vec![8, 9], 1)] {
            let encoded = encode_fec(&speech_signal(14), 20);
            let base = Instant::now();
            let mut jitter = JitterBuffer::new(); // N6 default + catch-up default on
            let mut decoder = VoiceDecoder::new().unwrap();
            let events: Vec<_> = encoded
                .iter()
                .enumerate()
                .filter(|(i, _)| !lost.contains(i))
                .map(|(i, bytes)| (i as u64 * 20, packet(i as u16, 0, i as u32 * 960, bytes)))
                .collect();
            let outputs = drive(&mut jitter, &mut decoder, base, events, 320);
            let stats = jitter.stats();
            assert_eq!(stats.fec_recovered, 1, "lost={lost:?}");
            assert_eq!(stats.fec_attempted, 1, "lost={lost:?}");
            assert_eq!(stats.fec_failed, 0, "lost={lost:?}");
            assert_eq!(stats.plc_frames, expect_plc, "lost={lost:?}");
            assert_eq!(stats.late, 0, "lost={lost:?}");
            assert_eq!(stats.overflow_dropped, 0, "lost={lost:?}");
            assert_eq!(stats.catchup_activations, 0, "lost={lost:?}");
            assert_eq!(stats.catchup_dropped_frames, 0, "lost={lost:?}");
            assert_eq!(non_silent_pattern(&outputs).len(), 14, "lost={lost:?}");
        }
    }

    #[test]
    fn default_n6_catchup_four_or_more_frame_gap_is_a_new_segment_without_fec() {
        // Locked P0 decision: >=4 consecutive lost frames are treated as the
        // start of a new speech segment by N6's seq-jump/end-grace path. No
        // PLC/FEC happens, and the missing frames are skipped. The sender-side
        // "speech start" marker + burst redundancy are future work; do not
        // change warmup_jump_frames here.
        for gap in 4..=6usize {
            let encoded = encode_fec(&speech_signal(24), 20);
            let base = Instant::now();
            let mut jitter = JitterBuffer::new();
            let mut decoder = VoiceDecoder::new().unwrap();
            let events: Vec<_> = encoded
                .iter()
                .enumerate()
                .filter(|(i, _)| !(8..8 + gap).contains(i))
                .map(|(i, bytes)| (i as u64 * 20, packet(i as u16, 0, i as u32 * 960, bytes)))
                .collect();
            let outputs = drive(&mut jitter, &mut decoder, base, events, 24 * 20 + 320);
            let stats = jitter.stats();
            assert_eq!(stats.fec_recovered, 0, "gap={gap}");
            assert_eq!(stats.plc_frames, 0, "gap={gap}");
            assert_eq!(stats.warmup_skipped, 4, "gap={gap}");
            assert_eq!(stats.resyncs, 0, "gap={gap}");
            assert_eq!(stats.new_segments, 0, "gap={gap}");
            assert_eq!(
                non_silent_pattern(&outputs).len(),
                24 - gap,
                "gap={gap}: missing burst is skipped, not concealed"
            );
        }
    }

    #[test]
    fn epoch_switch_never_uses_the_previous_epoch_packet_for_fec() {
        let encoded = encode_fec(&speech_signal(16), 20);
        let base = Instant::now();
        let mut jitter = JitterBuffer::new();
        let mut decoder = VoiceDecoder::new().unwrap();
        let mut events = Vec::new();
        for (i, bytes) in encoded.iter().enumerate() {
            if i == 7 {
                continue; // last frame of epoch 0 is lost
            }
            let epoch = if i < 8 { 0 } else { 1 };
            events.push((
                i as u64 * 20,
                packet(i as u16, epoch, i as u32 * 960, bytes),
            ));
        }
        let outputs = drive(&mut jitter, &mut decoder, base, events, 16 * 20 + 420);
        let stats = jitter.stats();
        assert_eq!(stats.epoch_switches, 1);
        assert_eq!(
            stats.fec_recovered, 0,
            "packet 8 from epoch 1 must not recover epoch-0 frame 7"
        );
        assert_eq!(stats.fec_attempted, 0);
        assert_eq!(stats.fec_failed, 0);
        assert_eq!(stats.plc_frames, 0);
        assert_eq!(stats.late, 0);
        assert_eq!(stats.resyncs, 0);
        // The new epoch starts a fresh segment; old buffered epoch-0 frames
        // (if any were not yet due) are cleared rather than concealed/FEC'd.
        let pattern = non_silent_pattern(&outputs);
        assert!(
            !pattern.contains('C'),
            "no concealment across epoch switch: {pattern}"
        );
        assert_eq!(pattern.chars().count() as u64, stats.played);
    }

    #[test]
    fn sequence_wraps_from_65535_to_zero() {
        let encoded = encode_plain(&sweep_signal(4));
        let expected = reference_decode(&encoded);
        let base = Instant::now();
        let mut jitter = new_legacy();
        let mut decoder = VoiceDecoder::new().unwrap();
        let seqs: [u16; 4] = [65534, 65535, 0, 1];
        let events = seqs
            .iter()
            .enumerate()
            .map(|(i, &seq)| (i as u64 * 20, packet(seq, 0, i as u32 * 960, &encoded[i])))
            .collect();
        let outputs = drive(&mut jitter, &mut decoder, base, events, 120);
        assert_eq!(non_silent_pattern(&outputs), "FFFF");
        assert_eq!(frames(&outputs), expected);
        assert_eq!(jitter.stats().late, 0);
    }

    #[test]
    fn epoch_change_clears_the_buffer_and_restarts() {
        let a = encode_plain(&sweep_signal(4));
        let b = encode_plain(&speech_signal(4));
        let expected_a = reference_decode(&a);
        let expected_b = reference_decode(&b);
        let base = Instant::now();
        let mut jitter = new_legacy();
        let mut decoder = VoiceDecoder::new().unwrap();
        let events_a: Vec<(u64, JitterPacket)> = (0..4usize)
            .map(|i| (i as u64 * 20, packet(i as u16, 0, i as u32 * 960, &a[i])))
            .collect();
        let mut outputs = drive(&mut jitter, &mut decoder, base, events_a, 120);
        // The mixer rebuilds the decoder on an epoch change (a slot may now be
        // a different speaker), so the reference for epoch 1 uses a fresh one.
        let mut decoder_b = VoiceDecoder::new().unwrap();
        let events_b: Vec<(u64, JitterPacket)> = (0..4usize)
            .map(|i| {
                (
                    200 + i as u64 * 20,
                    packet(i as u16, 1, i as u32 * 960, &b[i]),
                )
            })
            .collect();
        outputs.extend(drive(&mut jitter, &mut decoder_b, base, events_b, 320));
        let mut expected = expected_a;
        expected.extend(expected_b);
        assert_eq!(frames(&outputs), expected);
        assert_eq!(jitter.stats().epoch_switches, 1);
    }

    #[test]
    fn burst_delay_raises_target_and_it_returns_to_base() {
        let total = 100usize;
        let encoded = encode_plain(&sweep_signal(total));
        let base = Instant::now();
        let mut jitter = new_legacy();
        let mut decoder = VoiceDecoder::new().unwrap();
        let mut events = Vec::new();
        for (i, bytes) in encoded.iter().enumerate() {
            let at = i as u64 * 20 + if (5..=10).contains(&i) { 80 } else { 0 };
            events.push((at, packet(i as u16, 0, i as u32 * 960, bytes)));
        }
        events.sort_by_key(|(at, _)| *at);
        let mut outputs = Vec::new();
        let mut next = 0usize;
        let mut t = 0u64;
        let mut max_target = 0u32;
        while t <= 3000 {
            while next < events.len() && events[next].0 <= t {
                jitter.push(
                    events[next].1.clone(),
                    base + Duration::from_millis(events[next].0),
                );
                next += 1;
                max_target = max_target.max(jitter.target_delay_ms());
            }
            outputs.push(jitter.tick(base + Duration::from_millis(t), &mut decoder));
            max_target = max_target.max(jitter.target_delay_ms());
            if jitter.stats().played + jitter.stats().plc_frames + jitter.stats().fec_recovered
                >= total as u64
            {
                break;
            }
            t += 20;
        }
        assert_eq!(
            jitter.stats().played + jitter.stats().plc_frames + jitter.stats().fec_recovered,
            total as u64
        );
        assert_eq!(jitter.stats().resyncs, 0);
        assert!(max_target >= 80, "target never adapted: {max_target}");
        assert!(max_target <= jitter.config.max_delay_ms);
        assert_eq!(jitter.target_delay_ms(), 60);
        eprintln!(
            "burst: played={} concealed={} late={} resyncs={} max_target={max_target} final_target={} pattern={}",
            jitter.stats().played,
            jitter.stats().plc_frames + jitter.stats().fec_recovered,
            jitter.stats().late,
            jitter.stats().resyncs,
            jitter.target_delay_ms(),
            non_silent_pattern(&outputs)
        );
    }

    #[test]
    fn a_pause_is_a_new_speech_segment_and_does_not_pollute_jitter() {
        let total = 100usize;
        let encoded = encode_plain(&speech_signal(total));
        let base = Instant::now();
        let mut jitter = new_legacy();
        let mut decoder = VoiceDecoder::new().unwrap();
        // 1 s of speech (50 frames), then a 2 s gap, then 1 s of speech again.
        // Ticks run during the speech, then stop through the pause (like a
        // receiver that is only active while audio is flowing), then resume.
        let mut phase1 = Vec::new();
        for (i, bytes) in encoded.iter().enumerate().take(50) {
            phase1.push((i as u64 * 20, packet(i as u16, 0, i as u32 * 960, bytes)));
        }
        let mut outputs = drive(&mut jitter, &mut decoder, base, phase1, 1040);
        assert_eq!(frames(&outputs).len(), 50);
        // Second speech starts at 2000 ms.
        let mut t = 2000u64;
        let mut next = 50usize;
        while t <= 2000 + 60 + 49 * 20 {
            while next < total && next as u64 * 20 <= t - 2000 + (50 * 20) {
                // arrivals: frame i arrives at 2000 + (i - 50) * 20
                let at = 2000 + (next as u64 - 50) * 20;
                if at <= t {
                    jitter.push(
                        packet(next as u16, 0, next as u32 * 960, &encoded[next]),
                        base + Duration::from_millis(at),
                    );
                    next += 1;
                } else {
                    break;
                }
            }
            outputs.push(jitter.tick(base + Duration::from_millis(t), &mut decoder));
            t += 20;
        }
        assert_eq!(frames(&outputs).len(), total);
        assert_eq!(jitter.stats().new_segments, 1);
        assert_eq!(jitter.stats().resyncs, 0);
        assert!(
            jitter.jitter_ms() < 1.0,
            "J was polluted: {}",
            jitter.jitter_ms()
        );
        assert_eq!(jitter.target_delay_ms(), 60);
    }

    #[test]
    fn large_timestamp_jump_also_starts_a_new_segment() {
        let encoded = encode_plain(&speech_signal(12));
        let base = Instant::now();
        let mut jitter = new_legacy();
        let mut decoder = VoiceDecoder::new().unwrap();
        let mut events = Vec::new();
        for (i, bytes) in encoded.iter().enumerate().take(6) {
            events.push((i as u64 * 20, packet(i as u16, 0, i as u32 * 960, bytes)));
        }
        for (i, bytes) in encoded.iter().enumerate().skip(6) {
            // All frames 0..5 have played by 160 ms; a large ts discontinuity
            // at seq 6 starts a new speech segment without an arrival gap.
            let at = 240 + (i as u64 - 6) * 20;
            let ts = i as u32 * 960 + 100_000;
            events.push((at, packet(i as u16, 0, ts, bytes)));
        }
        let outputs = drive(&mut jitter, &mut decoder, base, events, 400);
        assert_eq!(frames(&outputs).len(), 12);
        assert_eq!(jitter.stats().new_segments, 1);
        assert!(jitter.jitter_ms() < 1.0);
    }

    #[test]
    fn buffer_over_500ms_drops_the_oldest_packets() {
        let encoded = encode_plain(&sweep_signal(30));
        let base = Instant::now();
        let mut jitter = new_legacy();
        for (i, bytes) in encoded.iter().enumerate() {
            jitter.push(
                packet(i as u16, 0, i as u32 * 960, bytes),
                base + Duration::from_millis(i as u64 * 20),
            );
        }
        assert_eq!(jitter.buffered_packets(), 25);
        assert_eq!(jitter.stats().overflow_dropped, 5);
        assert!(!jitter.packets.contains_key(&0));
        assert!(jitter.packets.contains_key(&5));
        assert!(jitter.packets.contains_key(&29));
    }

    #[test]
    fn target_delay_is_clamped_and_configurable_down_to_40ms() {
        let mut jitter = JitterBuffer::with_config(JitterConfig {
            base_delay_ms: 40,
            min_delay_ms: 40,
            ..legacy()
        });
        let encoded = encode_plain(&sweep_signal(12));
        let base = Instant::now();
        for (i, bytes) in encoded.iter().enumerate().take(10) {
            jitter.push(
                packet(i as u16, 0, i as u32 * 960, bytes),
                base + Duration::from_millis(i as u64 * 20),
            );
        }
        assert_eq!(jitter.target_delay_ms(), 40);
        // A delayed packet raises the estimate above the 40 ms floor.
        jitter.push(
            packet(10, 0, 10 * 960, &encoded[10]),
            base + Duration::from_millis(10 * 20 + 200),
        );
        let raised = jitter.target_delay_ms();
        assert!(raised > 40, "target did not move: {raised}");
        jitter.jitter_ms = 500.0;
        assert_eq!(jitter.target_delay_ms(), 200);
        let default = new_legacy();
        assert_eq!(default.target_delay_ms(), 60);
    }

    #[test]
    fn sliding_anchor_tracks_100_ppm_clock_drift() {
        // Sender frame period is 20.002 ms (100 ppm slower than the receiver's
        // 20 ms tick). Over 40,000 frames (13.3 min) arrivals drift ~80 ms late
        // versus a fixed first-packet anchor.
        let total = 40_000usize;
        let encoded = encode_plain(&sweep_signal(1));
        let base = Instant::now();
        let mut jitter = new_legacy();
        let mut decoder = VoiceDecoder::new().unwrap();
        let mut played = 0u64;
        let mut concealed = 0u64;
        for step in 0..(total as u64 + 40) {
            let now = base + Duration::from_micros(step * 20_000);
            if step < total as u64 {
                let arrival = base + Duration::from_micros(step * 20_002);
                jitter.push(
                    packet(step as u16, 0, step as u32 * 960, &encoded[0]),
                    arrival,
                );
            }
            match jitter.tick(now, &mut decoder) {
                JitterOutput::Frame(_) => played += 1,
                JitterOutput::Concealed(_) => concealed += 1,
                JitterOutput::Silence => {}
            }
            if played == total as u64 {
                break;
            }
        }
        eprintln!(
            "drift: played={played} concealed={concealed} resyncs={} anchor_ms={} target_ms={}",
            jitter.stats().resyncs,
            jitter.anchor_ms(),
            jitter.target_delay_ms()
        );
        assert_eq!(played, total as u64);
        assert_eq!(concealed, 0);
        assert_eq!(jitter.stats().resyncs, 0);
        // The sliding minimum anchor followed the drift (~79 ms), it did not
        // stay pinned to the first packet's 0.
        assert!(
            jitter.anchor_ms() > 50,
            "anchor did not move: {}",
            jitter.anchor_ms()
        );
        assert_eq!(jitter.target_delay_ms(), 60);
    }

    fn best_delay(source: &[i16], decoded: &[i16], max_delay: isize) -> isize {
        let window = source.len().min(decoded.len()).min(60_000);
        let eval = |delay: isize, stride: usize| -> f64 {
            let start = if delay < 0 { (-delay) as usize } else { 0 };
            let end = (source.len() as isize)
                .min(decoded.len() as isize - delay)
                .max(0) as usize;
            let end = end.min(window);
            if end <= start {
                return f64::MIN;
            }
            let mut sum = 0.0f64;
            let mut t = start;
            while t < end {
                sum += f64::from(source[t]) * f64::from(decoded[(t as isize + delay) as usize]);
                t += stride;
            }
            sum
        };
        let mut best = (0isize, f64::MIN);
        let mut delay = -max_delay;
        while delay <= max_delay {
            let score = eval(delay, 4);
            if score > best.1 {
                best = (delay, score);
            }
            delay += 8;
        }
        let center = best.0;
        let mut refined = (center, f64::MIN);
        for delay in (center - 8)..=(center + 8) {
            let score = eval(delay, 1);
            if score > refined.1 {
                refined = (delay, score);
            }
        }
        refined.0
    }

    fn snr_db(source: &[i16], decoded: &[i16], delay: isize) -> f64 {
        let start = if delay < 0 { (-delay) as usize } else { 0 };
        let end = (source.len() as isize)
            .min(decoded.len() as isize - delay)
            .max(0) as usize;
        let mut signal = 0.0f64;
        let mut error = 0.0f64;
        for t in start..end {
            let s = f64::from(source[t]);
            let d = f64::from(decoded[(t as isize + delay) as usize]);
            signal += s * s;
            error += (s - d) * (s - d);
        }
        10.0 * (signal / error.max(1e-12)).log10()
    }

    fn loss_mask(frames: usize, rate: f64, seed: u64) -> Vec<bool> {
        let mut state = seed;
        (0..frames)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let uniform = (state >> 33) as f64 / f64::from(1u32 << 31);
                uniform < rate
            })
            .collect()
    }

    fn simulate(encoded: &[Vec<u8>], mask: &[bool]) -> (Vec<JitterOutput>, JitterStats) {
        let base = Instant::now();
        let mut jitter = new_legacy();
        let mut decoder = VoiceDecoder::new().unwrap();
        let mut outputs = Vec::new();
        let frames = encoded.len();
        let last_due = (frames as u64 - 1) * 20 + 60;
        let mut t = 0u64;
        while t <= last_due {
            let i = (t / 20) as usize;
            if i < frames && !mask[i] {
                jitter.push(
                    packet(i as u16, 0, i as u32 * 960, &encoded[i]),
                    base + Duration::from_millis(i as u64 * 20),
                );
            }
            outputs.push(jitter.tick(base + Duration::from_millis(t), &mut decoder));
            t += 20;
        }
        (outputs, jitter.stats().clone())
    }

    fn outputs_to_pcm(outputs: &[JitterOutput]) -> Vec<i16> {
        let mut pcm = Vec::with_capacity(outputs.len() * FRAME_SAMPLES);
        for output in outputs {
            match output {
                JitterOutput::Frame(frame) | JitterOutput::Concealed(frame) => {
                    pcm.extend_from_slice(frame);
                }
                JitterOutput::Silence => pcm.extend(std::iter::repeat_n(0i16, FRAME_SAMPLES)),
            }
        }
        pcm
    }

    fn avg_kbps(packets: &[Vec<u8>], frames: usize) -> f64 {
        let bytes: usize = packets.iter().map(Vec::len).sum();
        bytes as f64 * 8.0 / (frames as f64 * 0.02) / 1000.0
    }

    #[test]
    fn loss_rate_report_compares_jitter_fec_against_no_fec() {
        let frames = 200;
        let signal = speech_signal(frames);
        // Speeds up the test: only 4 s of audio per rate.
        for (rate, seed) in [(0.05f64, 0x51u64), (0.10, 0x77), (0.20, 0x99)] {
            let mask = loss_mask(frames, rate, seed);
            let lost = mask.iter().filter(|&&lost| lost).count();

            let fec_packets = encode_fec(&signal, (rate * 100.0).round() as i32);
            let (fec_outputs, fec_stats) = simulate(&fec_packets, &mask);
            let fec_pcm = outputs_to_pcm(&fec_outputs);
            let fec_delay = best_delay(&signal, &fec_pcm, 6_000);
            let fec_snr = snr_db(&signal, &fec_pcm, fec_delay);

            let mut plain_encoder = VoiceEncoder::new().unwrap();
            plain_encoder.set_voice_signal(true).unwrap();
            let plain_packets = encode_with(&mut plain_encoder, &signal);
            let (plain_outputs, plain_stats) = simulate(&plain_packets, &mask);
            let plain_pcm = outputs_to_pcm(&plain_outputs);
            let plain_delay = best_delay(&signal, &plain_pcm, 6_000);
            let plain_snr = snr_db(&signal, &plain_pcm, plain_delay);

            eprintln!(
                "loss {:.0}% (lost {lost}/{frames}): with FEC: SNR {fec_snr:.2} dB, {:.2} kbps, FEC {} PLC {} silence {}; without FEC: SNR {plain_snr:.2} dB, {:.2} kbps, FEC {} PLC {} silence {}",
                rate * 100.0,
                avg_kbps(&fec_packets, frames),
                fec_stats.fec_recovered,
                fec_stats.plc_frames,
                fec_stats.silence_ticks,
                avg_kbps(&plain_packets, frames),
                plain_stats.fec_recovered,
                plain_stats.plc_frames,
                plain_stats.silence_ticks,
            );

            assert!(fec_stats.fec_recovered > 0);
            assert!(fec_snr > 0.0);
            assert!(plain_snr > 0.0);
            assert!(
                fec_snr >= plain_snr,
                "FEC should not hurt SNR at {:.0}%: {fec_snr:.2} < {plain_snr:.2}",
                rate * 100.0
            );
        }
    }

    #[test]
    fn jitter_config_defaults_keep_existing_values_and_new_defaults() {
        let config = JitterConfig::default();
        assert_eq!(config.base_delay_ms, 60);
        assert_eq!(config.min_delay_ms, 60);
        assert_eq!(config.max_delay_ms, 120);
        assert_eq!(config.max_buffer_ms, 500);
        assert_eq!(config.max_conceal, 5);
        assert_eq!(config.gap_reset_ms, 500);
        assert_eq!(config.adaptive_factor, 2.0);
        assert_eq!(config.jitter_smoothing, 16.0);
        assert_eq!(DEFAULT_ADAPTIVE_FACTOR, 2.0);
        assert_eq!(DEFAULT_JITTER_SMOOTHING, 16.0);
        // N6 is the approved default.
        assert_eq!(config.target_mode, TargetMode::Histogram);
        assert_eq!(config.histogram_quantile, 0.95);
        assert_eq!(config.histogram_slow_forgetting, 0.999);
        assert_eq!(config.histogram_fast_forgetting, 0.99);
        assert_eq!(config.histogram_min_packets, 100);
        assert_eq!(config.warmup_packets, 4);
        assert_eq!(config.warmup_jump_frames, 5);
        assert_eq!(config.end_grace_ms, 60);
        assert_eq!(config.catchup, CatchupConfig::default());
        assert!(config.catchup.enabled, "catch-up default on");
        assert_eq!(config.catchup.overflow_headroom_ms, 300);
        // Default-on catch-up does not change the target delay baseline.
        let mut default = JitterBuffer::new();
        assert_eq!(default.target_delay_ms(), 60);
        default.jitter_ms = 40.0;
        assert_eq!(default.target_delay_ms(), 60);

        // G0 / legacy EWMA stays available explicitly for A/B replay.
        let legacy = legacy();
        assert_eq!(legacy.target_mode, TargetMode::Ewma);
        assert_eq!(legacy.max_delay_ms, 200);
        assert_eq!(legacy.warmup_packets, 0);
        assert_eq!(legacy.end_grace_ms, 0);
        assert!(!legacy.catchup.enabled, "legacy G0 keeps catch-up off");
        let mut legacy_jitter = new_legacy();
        legacy_jitter.jitter_ms = 40.0;
        assert_eq!(legacy_jitter.target_delay_ms(), 140, "60 + 2 * 40");
        // The window/segment limits are unchanged.
        assert_eq!(DEFAULT_BASE_DELAY_MS, 60);
        assert_eq!(DEFAULT_MIN_DELAY_MS, 60);
        assert_eq!(DEFAULT_MAX_DELAY_MS, 120);
    }

    #[test]
    fn adaptive_factor_scales_the_jitter_term_of_the_target() {
        let target = |factor: f64| {
            let mut jitter = JitterBuffer::with_config(JitterConfig {
                adaptive_factor: factor,
                ..legacy()
            });
            jitter.jitter_ms = 40.0;
            jitter.target_delay_ms()
        };
        // 60 + factor * 40, rounded to the 20 ms grid: all multiples of 20.
        assert_eq!(target(2.0), 140);
        assert_eq!(target(1.5), 120);
        assert_eq!(target(1.0), 100);
        assert_eq!(target(0.0), 60, "factor 0 freezes the target at base");
        // min/max clamping still applies with a custom factor.
        let mut clamped = JitterBuffer::with_config(JitterConfig {
            adaptive_factor: 1.0,
            min_delay_ms: 40,
            max_delay_ms: 100,
            ..legacy()
        });
        clamped.jitter_ms = 500.0;
        assert_eq!(clamped.target_delay_ms(), 100);
        clamped.jitter_ms = 0.0;
        assert_eq!(clamped.target_delay_ms(), 60);
    }

    #[test]
    fn jitter_smoothing_changes_the_ewma_response() {
        let jitter_after_one_step = |smoothing: f64| {
            let mut jitter = JitterBuffer::with_config(JitterConfig {
                jitter_smoothing: smoothing,
                ..legacy()
            });
            let t0 = Instant::now();
            jitter.push(packet(0, 0, 0, &[]), t0);
            // First deviation: a 100 ms gap where 20 ms was expected -> 80 ms.
            jitter.push(packet(1, 0, 960, &[]), t0 + Duration::from_millis(100));
            jitter.jitter_ms()
        };
        // J starts at 0; J += (80 - J) / smoothing.
        let slow = jitter_after_one_step(16.0);
        let fast = jitter_after_one_step(8.0);
        assert!((slow - 5.0).abs() < 1e-6, "smoothing 16 -> 5.0, got {slow}");
        assert!(
            (fast - 10.0).abs() < 1e-6,
            "smoothing 8 -> 10.0, got {fast}"
        );
        assert!(fast > slow, "a lower divisor must react faster");
        // A non-positive smoothing value falls back to 1 instead of dividing
        // by zero (CLI validates 2..=64; this guards direct library use).
        let safe = jitter_after_one_step(0.0);
        assert!(
            (safe - 80.0).abs() < 1e-6,
            "clamped divisor 1 -> 80, got {safe}"
        );
    }

    #[test]
    fn jitter_config_validate_rejects_out_of_range_tunings() {
        assert!(JitterConfig::default().validate().is_ok());
        let bad = [
            JitterConfig {
                base_delay_ms: 10,
                ..JitterConfig::default()
            },
            JitterConfig {
                min_delay_ms: 80,
                ..JitterConfig::default()
            },
            JitterConfig {
                max_delay_ms: 40,
                ..JitterConfig::default()
            },
            JitterConfig {
                adaptive_factor: 4.5,
                ..JitterConfig::default()
            },
            JitterConfig {
                jitter_smoothing: 1.0,
                ..JitterConfig::default()
            },
        ];
        for config in bad {
            assert!(config.validate().is_err(), "should reject: {config:?}");
        }
        assert!(
            JitterConfig {
                base_delay_ms: 40,
                min_delay_ms: 40,
                adaptive_factor: 1.5,
                jitter_smoothing: 8.0,
                ..JitterConfig::default()
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn seq_jump_warmup_excludes_only_speech_starts_not_post_stall_bursts() {
        let config = JitterConfig {
            warmup_packets: 4,
            warmup_jump_frames: 5,
            ..JitterConfig::default()
        };
        let mut jitter = JitterBuffer::with_config(config);
        let base = Instant::now();
        let mut events: Vec<(u16, u64)> = Vec::new();
        // First speech run: seq 0..9 at 20 ms spacing.
        for seq in 0..10u16 {
            events.push((seq, u64::from(seq) * 20));
        }
        // Network stall: seq 10..13 arrive as a burst after a 220 ms arrival
        // gap, then seq 14..19 resume normally. Seq is contiguous, so none of
        // these must be treated as a speech start / warm-up.
        for seq in 10..14u16 {
            events.push((seq, 400));
        }
        for seq in 14..20u16 {
            events.push((seq, 420 + u64::from(seq - 14) * 20));
        }
        // Real speech start after silence: seq jumps from 19 to 40 (21 frames).
        // Arrival burst is the sender pre-roll: seq 40..42 together, 43 at +5 ms.
        events.extend([
            (40, 900),
            (41, 900),
            (42, 900),
            (43, 905),
            (44, 925),
            (45, 945),
            (46, 965),
            (47, 985),
        ]);
        let pushed = events.len() as u64;
        for (seq, at_ms) in events {
            jitter.push(
                JitterPacket {
                    seq,
                    epoch: 0,
                    ts: u32::from(seq) * 960,
                    opus: Vec::new(),
                },
                base + Duration::from_millis(at_ms),
            );
        }
        assert_eq!(jitter.stats().pushed, pushed);
        assert_eq!(jitter.stats().warmup_skipped, 4);
        assert_eq!(jitter.stats().warmup_late, 0);
        assert_eq!(jitter.stats().warmup_delay_over_100ms, 0);
        assert_eq!(jitter.stats().warmup_flagged, 0);
    }

    #[test]
    fn warmup_flagged_counts_delay_over_100ms_against_post_warmup_anchor() {
        let config = JitterConfig {
            warmup_packets: 4,
            warmup_jump_frames: 5,
            ..JitterConfig::default()
        };
        let mut jitter = JitterBuffer::with_config(config);
        let base = Instant::now();
        let mut events: Vec<(u16, u64)> =
            (0..10u16).map(|seq| (seq, u64::from(seq) * 20)).collect();
        // Seq jump to 40 at t=900: pre-roll 40..43 arrives compressed, then the
        // steady packets 44..51 arrive every 10 ms (network compression), which
        // pulls the anchor down and makes the first pre-roll delays exceed 100 ms.
        events.extend([
            (40, 900),
            (41, 900),
            (42, 900),
            (43, 905),
            (44, 925),
            (45, 935),
            (46, 945),
            (47, 955),
            (48, 965),
            (49, 975),
            (50, 985),
            (51, 995),
        ]);
        for (seq, at_ms) in events {
            jitter.push(
                JitterPacket {
                    seq,
                    epoch: 0,
                    ts: u32::from(seq) * 960,
                    opus: Vec::new(),
                },
                base + Duration::from_millis(at_ms),
            );
        }
        assert_eq!(jitter.stats().warmup_skipped, 4);
        assert_eq!(jitter.stats().warmup_late, 0);
        assert_eq!(jitter.stats().warmup_delay_over_100ms, 2);
        assert_eq!(jitter.stats().warmup_flagged, 2);
    }

    #[test]
    fn end_grace_suppresses_tail_plc_and_contiguous_seq_resumes_same_run() {
        let config = JitterConfig {
            warmup_packets: 4,
            warmup_jump_frames: 5,
            end_grace_ms: 60,
            ..JitterConfig::default()
        };
        let encoded = encode_plain(&sweep_signal(8));
        let base = Instant::now();
        let mut jitter = JitterBuffer::with_config(config);
        let mut decoder = VoiceDecoder::new().unwrap();
        let events: Vec<(u64, JitterPacket)> = (0..6u16)
            .map(|seq| {
                (
                    u64::from(seq) * 20,
                    packet(seq, 0, u32::from(seq) * 960, &encoded[seq as usize]),
                )
            })
            .collect();
        let outputs = drive(&mut jitter, &mut decoder, base, events, 400);
        assert_eq!(frames(&outputs).len(), 6);
        // No legacy 5-frame tail PLC and no resync: end_grace ended the run.
        assert_eq!(jitter.stats().played, 6);
        assert_eq!(jitter.stats().plc_frames, 0);
        assert_eq!(jitter.stats().plc_tail_frames, 0);
        assert_eq!(jitter.stats().plc_mid_frames, 0);
        assert_eq!(jitter.stats().resyncs, 0);
        assert_eq!(jitter.stats().speech_ends, 1);
        assert_eq!(jitter.stats().new_segments, 0);
        assert_eq!(jitter.stats().warmup_skipped, 0);

        // A seq-contiguous packet after the end (same speech run, delayed) must
        // not start a new segment or a warm-up; it resumes and plays.
        jitter.push(
            packet(6, 0, 6 * 960, &encoded[6]),
            base + Duration::from_millis(500),
        );
        let output = jitter.tick(base + Duration::from_millis(520), &mut decoder);
        assert!(matches!(output, JitterOutput::Frame(_)));
        assert_eq!(jitter.stats().played, 7);
        assert_eq!(jitter.stats().speech_ends, 1);
        assert_eq!(jitter.stats().end_grace_resumes, 1);
        assert_eq!(jitter.stats().warmup_skipped, 0);
        assert_eq!(jitter.stats().new_segments, 0);
        assert_eq!(jitter.stats().plc_frames, 0);
    }

    #[test]
    fn plc_split_counts_mid_loss_and_legacy_tail_separately() {
        let encoded = encode_plain(&sweep_signal(8));
        let base = Instant::now();
        let mut jitter = new_legacy();
        let mut decoder = VoiceDecoder::new().unwrap();
        // seq 4 is lost mid-speech; seq 0..3 and 5..7 arrive normally.
        let mut events: Vec<(u64, JitterPacket)> = Vec::new();
        for seq in [0u16, 1, 2, 3, 5, 6, 7] {
            events.push((
                u64::from(seq) * 20,
                packet(seq, 0, u32::from(seq) * 960, &encoded[seq as usize]),
            ));
        }
        let _ = drive(&mut jitter, &mut decoder, base, events, 400);
        let stats = jitter.stats();
        assert_eq!(
            stats.plc_mid_frames, 1,
            "missing seq 4 with later packets is mid PLC"
        );
        assert_eq!(
            stats.plc_tail_frames, 5,
            "legacy 5-frame tail after last packet"
        );
        assert_eq!(stats.plc_frames, 6);
        assert_eq!(stats.resyncs, 1);
        assert_eq!(
            stats.plc_frames,
            stats.plc_mid_frames + stats.plc_tail_frames
        );
    }

    #[test]
    fn post_stall_burst_after_end_grace_is_not_warmup_or_a_new_segment() {
        let config = JitterConfig {
            warmup_packets: 4,
            warmup_jump_frames: 5,
            end_grace_ms: 60,
            ..JitterConfig::default()
        };
        let encoded = encode_plain(&sweep_signal(16));
        let base = Instant::now();
        let mut jitter = JitterBuffer::with_config(config);
        let mut decoder = VoiceDecoder::new().unwrap();
        let mut events: Vec<(u64, JitterPacket)> = (0..10u16)
            .map(|seq| {
                (
                    u64::from(seq) * 20,
                    packet(seq, 0, u32::from(seq) * 960, &encoded[seq as usize]),
                )
            })
            .collect();
        // 720 ms later the network delivers seq 10..13 as one contiguous burst
        // (the byte stream was stalled, not silent): same speech run, no warm-up.
        for seq in 10..14u16 {
            events.push((
                900,
                packet(seq, 0, u32::from(seq) * 960, &encoded[seq as usize]),
            ));
        }
        let _ = drive(&mut jitter, &mut decoder, base, events, 1100);
        let stats = jitter.stats();
        assert_eq!(
            stats.warmup_skipped, 0,
            "contiguous seq after a stall is not warm-up"
        );
        assert_eq!(
            stats.new_segments, 0,
            "contiguous seq after end_grace is not a new segment"
        );
        assert!(stats.end_grace_resumes >= 1);
        assert_eq!(stats.played, 14);
        assert_eq!(stats.plc_tail_frames, 0);
        assert_eq!(stats.plc_mid_frames, 0);
        assert_eq!(stats.decode_errors, 0);
    }

    #[test]
    fn delay_histogram_quantile_uses_upper_bin_edge_and_respects_q() {
        let mut histogram = DelayHistogram::new();
        for _ in 0..90 {
            histogram.update(0.0, 1.0);
        }
        for _ in 0..5 {
            histogram.update(100.0, 1.0);
        }
        for _ in 0..5 {
            histogram.update(300.0, 1.0);
        }
        assert_eq!(histogram.quantile_upper_ms(0.90), Some(20));
        assert_eq!(histogram.quantile_upper_ms(0.95), Some(120));
        assert_eq!(histogram.quantile_upper_ms(0.97), Some(320));
        // A delay beyond the 1000 ms range lands in the clamped last bin.
        let mut overflow = DelayHistogram::new();
        overflow.update(5000.0, 1.0);
        assert_eq!(overflow.quantile_upper_ms(0.97), Some(1000));
    }

    #[test]
    fn histogram_target_cold_start_fallback_and_buffer_capacity_cap() {
        let cold = JitterConfig {
            target_mode: TargetMode::Histogram,
            base_delay_ms: 100,
            min_delay_ms: 60,
            max_delay_ms: 200,
            histogram_min_packets: 10,
            histogram_fast_forgetting: 0.0,
            ..JitterConfig::default()
        };
        let base = Instant::now();
        let mut jitter = JitterBuffer::with_config(cold);
        let push = |jitter: &mut JitterBuffer, seq: u16, at_ms: u64| {
            jitter.push(
                JitterPacket {
                    seq,
                    epoch: 0,
                    ts: u32::from(seq) * 960,
                    opus: Vec::new(),
                },
                base + Duration::from_millis(at_ms),
            );
        };
        for seq in 0..9u16 {
            push(&mut jitter, seq, u64::from(seq) * 20);
        }
        assert_eq!(
            jitter.target_delay_ms(),
            100,
            "below histogram_min_packets falls back to base_delay_ms"
        );
        push(&mut jitter, 9, 180);
        assert_eq!(
            jitter.target_delay_ms(),
            60,
            "histogram q upper bin 20 clamps to min 60"
        );

        // 75% of max_buffer_ms = 150 ms → floor to 20 ms grid = 140 ms; this
        // overrides a larger max_delay_ms (500).
        let capped = JitterConfig {
            target_mode: TargetMode::Histogram,
            histogram_min_packets: 1,
            max_delay_ms: 500,
            max_buffer_ms: 200,
            ..JitterConfig::default()
        };
        assert!(capped.validate().is_ok(), "{:?}", capped.validate());
        let mut jitter = JitterBuffer::with_config(capped);
        push(&mut jitter, 0, 0);
        // 460 ms delay: arrival gap 480 ms is below gap_reset_ms (500), so it is
        // measured by the histogram instead of starting a legacy new segment.
        push(&mut jitter, 1, 480);
        assert_eq!(jitter.target_delay_ms(), 140);
    }

    #[test]
    fn histogram_fast_guard_reacts_to_burst_then_recovers_while_slow_only_stays_low() {
        fn config(fast: f64) -> JitterConfig {
            JitterConfig {
                target_mode: TargetMode::Histogram,
                histogram_quantile: 0.97,
                histogram_slow_forgetting: 0.9993,
                histogram_fast_forgetting: fast,
                histogram_min_packets: 100,
                max_delay_ms: 200,
                ..JitterConfig::default()
            }
        }
        let base = Instant::now();
        let mut fast_guard = JitterBuffer::with_config(config(0.99));
        let mut slow_only = JitterBuffer::with_config(config(0.0));
        let push = |jitter: &mut JitterBuffer, seq: u16, at_ms: u64| {
            jitter.push(
                JitterPacket {
                    seq,
                    epoch: 0,
                    ts: u32::from(seq) * 960,
                    opus: Vec::new(),
                },
                base + Duration::from_millis(at_ms),
            );
        };
        // 2000 normal packets (d = 0).
        for seq in 0..2000u16 {
            push(&mut fast_guard, seq, u64::from(seq) * 20);
            push(&mut slow_only, seq, u64::from(seq) * 20);
        }
        assert_eq!(fast_guard.target_delay_ms(), 60);
        assert_eq!(slow_only.target_delay_ms(), 60);

        // A 5-packet burst 300-400 ms late is ~0.4% of slow mass (q97 unmoved)
        // but ~5% of fast mass (q97 jumps; target clamps to max 200 ms).
        for seq in 2000..2005u16 {
            push(&mut fast_guard, seq, 40_400);
            push(&mut slow_only, seq, 40_400);
        }
        assert_eq!(
            slow_only.target_delay_ms(),
            60,
            "slow 0.9993 histogram must ignore a 5-packet burst"
        );
        assert_eq!(
            fast_guard.target_delay_ms(),
            200,
            "fast 0.99 spike guard raises the target to the cap"
        );

        // 200 normal packets (d = 0) decay the fast histogram back to baseline.
        for seq in 2005..2205u16 {
            let at = u64::from(seq) * 20;
            push(&mut fast_guard, seq, at);
            push(&mut slow_only, seq, at);
        }
        assert_eq!(fast_guard.target_delay_ms(), 60);
        assert_eq!(slow_only.target_delay_ms(), 60);
    }

    #[test]
    fn histogram_target_skips_seq_jump_warmup_and_reports_flagged_delay() {
        let config = JitterConfig {
            target_mode: TargetMode::Histogram,
            warmup_packets: 4,
            warmup_jump_frames: 5,
            histogram_min_packets: 10,
            ..JitterConfig::default()
        };
        let base = Instant::now();
        let mut jitter = JitterBuffer::with_config(config);
        let push = |jitter: &mut JitterBuffer, seq: u16, at_ms: u64| {
            jitter.push(
                JitterPacket {
                    seq,
                    epoch: 0,
                    ts: u32::from(seq) * 960,
                    opus: Vec::new(),
                },
                base + Duration::from_millis(at_ms),
            );
        };
        // First run fills the histogram with zero-delay samples.
        for seq in 0..100u16 {
            push(&mut jitter, seq, u64::from(seq) * 20);
        }
        assert_eq!(jitter.target_delay_ms(), 60);

        // Seq jump from 99 to 200. Pre-roll 200..203 arrives compressed, and the
        // steady packets 204..213 are compressed to 10 ms spacing, which pulls
        // the post-warm-up anchor down to -145 ms: the excluded warm-up delays
        // would be 145/125/105/90 ms (3 flagged), while the accepted packets
        // have zero delay and must not raise the target.
        let mut arrivals: Vec<(u16, u64)> =
            vec![(200, 3000), (201, 3000), (202, 3000), (203, 3005)];
        for seq in 204..214u16 {
            arrivals.push((seq, 3015 + u64::from(seq - 204) * 10));
        }
        for (seq, at) in arrivals {
            push(&mut jitter, seq, at);
        }
        let stats = jitter.stats();
        assert_eq!(stats.warmup_skipped, 4);
        assert_eq!(stats.warmup_late, 0);
        assert_eq!(stats.warmup_delay_over_100ms, 3);
        assert_eq!(stats.warmup_flagged, 3);
        assert_eq!(
            jitter.target_delay_ms(),
            60,
            "warm-up packets must not enter the histogram target"
        );
    }

    fn catchup_config() -> CatchupConfig {
        CatchupConfig {
            enabled: true,
            ..CatchupConfig::default()
        }
    }

    #[test]
    fn catchup_drops_low_energy_frame_and_plays_next_due_frame_in_same_tick() {
        // Encoded digital silence decodes well below -40 dBFS.
        let encoded = encode_plain(&vec![0i16; 12 * FRAME_SAMPLES]);
        let base = Instant::now();
        let config = JitterConfig {
            catchup: catchup_config(),
            ..JitterConfig::default()
        };
        let mut jitter = JitterBuffer::with_config(config);
        let mut decoder = VoiceDecoder::new().unwrap();
        for seq in 0..8u16 {
            jitter.push(
                packet(seq, 0, u32::from(seq) * 960, &encoded[seq as usize]),
                base,
            );
        }
        let mut outputs = Vec::new();
        for ms in (0..=140).step_by(20) {
            outputs.push(jitter.tick(base + Duration::from_millis(ms), &mut decoder));
        }
        let stats = jitter.stats();
        assert_eq!(
            stats.catchup_activations, 1,
            "8 buffered frames => excess 100 ms"
        );
        assert_eq!(
            stats.catchup_dropped_frames, 2,
            "two low-energy frames dropped"
        );
        assert_eq!(stats.played, 6, "8 arrivals - 2 drops, audible frames only");
        assert_eq!(frames(&outputs).len(), 6);
        assert_eq!(stats.late, 0);
        assert_eq!(stats.plc_frames, 0);
        assert_eq!(stats.overflow_dropped, 0);
        assert_eq!(stats.catchup_emergency_events, 0);
    }

    #[test]
    fn default_catchup_low_energy_drop_still_works_with_fec_enabled_packets() {
        // FEC-on silent packets exercise the default N6+catch-up path: catch-up
        // still drops low-energy frames in the same tick with no PLC/FEC counts.
        let encoded = encode_fec(&vec![0i16; 12 * FRAME_SAMPLES], 20);
        let base = Instant::now();
        let mut jitter = JitterBuffer::new(); // catch-up default on
        let mut decoder = VoiceDecoder::new().unwrap();
        for (seq, bytes) in encoded.iter().take(8).enumerate() {
            jitter.push(packet(seq as u16, 0, seq as u32 * 960, bytes), base);
        }
        for ms in (0..=140).step_by(20) {
            let _ = jitter.tick(base + Duration::from_millis(ms), &mut decoder);
        }
        let stats = jitter.stats();
        assert_eq!(stats.catchup_activations, 1);
        assert_eq!(stats.catchup_dropped_frames, 2);
        assert_eq!(stats.played, 6);
        assert_eq!(stats.fec_recovered, 0);
        assert_eq!(stats.fec_attempted, 0);
        assert_eq!(stats.plc_frames, 0);
        assert_eq!(stats.late, 0);
        assert_eq!(stats.overflow_dropped, 0);
    }

    #[test]
    fn catchup_disabled_ignores_tuning_fields_and_keeps_hard_cap() {
        let encoded = encode_plain(&vec![0i16; 12 * FRAME_SAMPLES]);
        let base = Instant::now();
        let no_catchup = JitterConfig {
            catchup: CatchupConfig {
                enabled: false,
                ..CatchupConfig::default()
            },
            ..JitterConfig::default()
        };
        let mut jitter = JitterBuffer::with_config(no_catchup.clone());
        let mut decoder = VoiceDecoder::new().unwrap();
        for seq in 0..8u16 {
            jitter.push(
                packet(seq, 0, u32::from(seq) * 960, &encoded[seq as usize]),
                base,
            );
        }
        for ms in (0..=140).step_by(20) {
            let _ = jitter.tick(base + Duration::from_millis(ms), &mut decoder);
        }
        let stats = jitter.stats();
        assert_eq!(stats.played, 8);
        assert_eq!(stats.catchup_activations, 0);
        assert_eq!(stats.catchup_dropped_frames, 0);
        assert_eq!(stats.catchup_emergency_events, 0);
        assert_eq!(stats.catchup_emergency_dropped_frames, 0);
        // Explicitly disabled catch-up with non-default tuning fields must also
        // keep target-only behavior (no headroom, no drop, no counters).
        let off = JitterConfig {
            catchup: CatchupConfig {
                enabled: false,
                overflow_headroom_ms: 100,
                low_energy_dbfs: -10.0,
                ..CatchupConfig::default()
            },
            ..no_catchup
        };
        let mut jitter = JitterBuffer::with_config(off);
        for seq in 0..8u16 {
            jitter.push(
                packet(seq, 0, u32::from(seq) * 960, &encoded[seq as usize]),
                base,
            );
        }
        for ms in (0..=140).step_by(20) {
            let _ = jitter.tick(base + Duration::from_millis(ms), &mut decoder);
        }
        let stats = jitter.stats();
        assert_eq!(stats.played, 8);
        assert_eq!(stats.catchup_dropped_frames, 0);
        assert_eq!(stats.overflow_dropped, 0);
    }

    #[test]
    fn catchup_headroom_moves_soft_cap_to_30_or_40_frames() {
        fn push_n(jitter: &mut JitterBuffer, count: usize, base: Instant) -> u16 {
            for seq in 0..count {
                jitter.push(
                    JitterPacket {
                        seq: seq as u16,
                        epoch: 0,
                        ts: seq as u32 * 960,
                        opus: Vec::new(),
                    },
                    base,
                );
            }
            count as u16
        }
        let base = Instant::now();
        let mut off = JitterBuffer::with_config(JitterConfig {
            catchup: CatchupConfig {
                enabled: false,
                ..CatchupConfig::default()
            },
            ..JitterConfig::default()
        });
        push_n(&mut off, 26, base);
        assert_eq!(
            off.stats().overflow_dropped,
            1,
            "catch-up off keeps the 25-frame hard cap"
        );

        for (headroom, limit) in [(100u32, 30usize), (300u32, 40usize)] {
            let config = JitterConfig {
                catchup: CatchupConfig {
                    enabled: true,
                    overflow_headroom_ms: headroom,
                    ..CatchupConfig::default()
                },
                ..JitterConfig::default()
            };
            let mut jitter = JitterBuffer::with_config(config);
            let next_seq = push_n(&mut jitter, limit, base);
            assert_eq!(jitter.stats().overflow_dropped, 0, "headroom {headroom}");
            assert_eq!(jitter.buffered_packets(), limit);
            jitter.push(
                JitterPacket {
                    seq: next_seq,
                    epoch: 0,
                    ts: u32::from(next_seq) * 960,
                    opus: Vec::new(),
                },
                base,
            );
            assert_eq!(jitter.stats().overflow_dropped, 1, "above soft cap");
        }
    }

    #[test]
    fn catchup_emergency_drops_oldest_to_target_and_has_switch() {
        let encoded = encode_plain(&speech_signal(110));
        let base = Instant::now();
        let run = |emergency_enabled: bool| {
            let config = JitterConfig {
                catchup: CatchupConfig {
                    enabled: true,
                    emergency_enabled,
                    ..CatchupConfig::default()
                },
                ..JitterConfig::default()
            };
            let mut jitter = JitterBuffer::with_config(config);
            let mut decoder = VoiceDecoder::new().unwrap();
            // 30 high-energy frames arrive as a burst, then one per tick: the
            // buffer stays ~30 frames (excess ~540 ms) for > 1 s and no frame
            // is low-energy, so only the emergency fallback can act.
            for seq in 0..30u16 {
                jitter.push(
                    packet(seq, 0, u32::from(seq) * 960, &encoded[seq as usize]),
                    base,
                );
            }
            for k in 0..=70u16 {
                let seq = 30 + k;
                let at = base + Duration::from_millis(u64::from(k) * 20);
                jitter.push(
                    packet(seq, 0, u32::from(seq) * 960, &encoded[seq as usize]),
                    at,
                );
                let _ = jitter.tick(at, &mut decoder);
            }
            (
                jitter.stats().catchup_emergency_events,
                jitter.stats().catchup_emergency_dropped_frames,
                jitter.stats().catchup_dropped_frames,
                jitter.buffered_packets(),
            )
        };
        let (events, dropped, low_drops, buffered) = run(true);
        assert_eq!(events, 1, "one emergency episode after 1 s high excess");
        assert!(
            dropped >= 20,
            "emergency drops down near target, got {dropped}"
        );
        assert_eq!(low_drops, 0, "all frames are high-energy");
        assert!(
            buffered <= 8,
            "buffer must return near target (target 3 + stop 2), got {buffered}"
        );

        let (events, dropped, low_drops, buffered) = run(false);
        assert_eq!(events, 0);
        assert_eq!(dropped, 0);
        assert_eq!(low_drops, 0);
        assert!(
            buffered >= 20,
            "without emergency the backlog persists: {buffered}"
        );
    }
}
