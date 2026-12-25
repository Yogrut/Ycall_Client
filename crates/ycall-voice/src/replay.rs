//! Offline replay of an arrival trace (`--dump-arrivals`) through the real
//! [`JitterBuffer`], one [JitterConfig] at a time.
//!
//! The trace is the exact input the receiver's jitter buffer saw: one CSV row
//! per `session.recv()` result, recorded **before** the bounded receive queue
//! (so a full queue never loses a trace row):
//!
//! ```text
//! arrival_us,seq,ts,epoch,len,slot,payload_b64
//! ```
//!
//! `arrival_us` is a monotonic microsecond offset from the first received
//! audio frame; `payload_b64` is the original Opus packet (needed for real
//! decoding/FEC statistics). The replay uses a virtual clock only: the same
//! trace and config always produce the same summary. Ticker phase relative to
//! packet arrivals is unknown in a real call, so every config is replayed for
//! each phase in `ReplayOptions::phases_ms` (default 0/5/10/15 ms) and the
//! reported counts are the worst value over those phases.

use crate::codec::VoiceDecoder;
use crate::jitter::{
    CatchupConfig, FRAME_MS, JitterBuffer, JitterConfig, JitterPacket, TargetMode,
    legacy_ewma_config,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

/// CSV header written by `--dump-arrivals` and accepted by the parser.
pub const ARRIVAL_CSV_HEADER: &str = "arrival_us,seq,ts,epoch,len,slot,payload_b64";

/// One received AUDIO frame, before it enters the receive queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArrivalRow {
    pub arrival_us: u64,
    pub seq: u16,
    pub ts: u32,
    pub epoch: u16,
    pub slot: u8,
    pub payload: Vec<u8>,
}

impl ArrivalRow {
    /// One CSV data line (no trailing newline).
    pub fn to_csv_line(&self) -> String {
        format!(
            "{},{},{},{},{},{},{}",
            self.arrival_us,
            self.seq,
            self.ts,
            self.epoch,
            self.payload.len(),
            self.slot,
            STANDARD.encode(&self.payload)
        )
    }
}

/// Parsed arrival trace, in arrival order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArrivalTrace {
    pub rows: Vec<ArrivalRow>,
}

impl ArrivalTrace {
    /// Slots present in the trace, ascending.
    pub fn slots(&self) -> Vec<u8> {
        let mut slots: Vec<u8> = self.rows.iter().map(|row| row.slot).collect();
        slots.sort_unstable();
        slots.dedup();
        slots
    }

    /// Keep only one slot (no-op when `slot` is None).
    pub fn for_slot(&self, slot: Option<u8>) -> ArrivalTrace {
        match slot {
            Some(wanted) => ArrivalTrace {
                rows: self
                    .rows
                    .iter()
                    .filter(|row| row.slot == wanted)
                    .cloned()
                    .collect(),
            },
            None => self.clone(),
        }
    }
}

/// Parse the `--dump-arrivals` CSV. Blank lines and `#` comment lines are
/// ignored; the first non-comment line must be [`ARRIVAL_CSV_HEADER`].
pub fn parse_arrivals_csv(text: &str) -> Result<ArrivalTrace, String> {
    let mut rows = Vec::new();
    let mut saw_header = false;
    let mut previous_arrival = 0u64;
    for (line_number, raw_line) in text.lines().enumerate() {
        let line_number = line_number + 1;
        let line = raw_line.trim_end_matches('\r').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix('\u{feff}').unwrap_or(line);
        if !saw_header {
            if line != ARRIVAL_CSV_HEADER {
                return Err(format!(
                    "第 {line_number} 行：表头应为 `{ARRIVAL_CSV_HEADER}`，实际是 `{line}`"
                ));
            }
            saw_header = true;
            continue;
        }
        let fields: Vec<&str> = line.split(',').collect();
        if fields.len() != 7 {
            return Err(format!(
                "第 {line_number} 行：需要 7 列（{ARRIVAL_CSV_HEADER}），实际 {} 列",
                fields.len()
            ));
        }
        let parse_u64 = |value: &str, what: &str| -> Result<u64, String> {
            value
                .parse::<u64>()
                .map_err(|_| format!("第 {line_number} 行：{what} 不是整数：`{value}`"))
        };
        let arrival_us = parse_u64(fields[0], "arrival_us")?;
        let seq = u16::try_from(parse_u64(fields[1], "seq")?)
            .map_err(|_| format!("第 {line_number} 行：seq 超出 u16：`{}`", fields[1]))?;
        let ts = u32::try_from(parse_u64(fields[2], "ts")?)
            .map_err(|_| format!("第 {line_number} 行：ts 超出 u32：`{}`", fields[2]))?;
        let epoch = u16::try_from(parse_u64(fields[3], "epoch")?)
            .map_err(|_| format!("第 {line_number} 行：epoch 超出 u16：`{}`", fields[3]))?;
        let len = parse_u64(fields[4], "len")?;
        let slot = u8::try_from(parse_u64(fields[5], "slot")?)
            .map_err(|_| format!("第 {line_number} 行：slot 超出 u8：`{}`", fields[5]))?;
        let payload = STANDARD
            .decode(fields[6])
            .map_err(|error| format!("第 {line_number} 行：payload_b64 解码失败：{error}"))?;
        if payload.len() as u64 != len {
            return Err(format!(
                "第 {line_number} 行：len={len} 与 payload 实际长度 {} 不一致",
                payload.len()
            ));
        }
        if rows.last().is_some() && arrival_us < previous_arrival {
            return Err(format!(
                "第 {line_number} 行：arrival_us 必须单调不减（{arrival_us} < {previous_arrival}）"
            ));
        }
        previous_arrival = arrival_us;
        rows.push(ArrivalRow {
            arrival_us,
            seq,
            ts,
            epoch,
            slot,
            payload,
        });
    }
    if !saw_header {
        return Err(format!("trace 为空或缺少表头 `{ARRIVAL_CSV_HEADER}`"));
    }
    Ok(ArrivalTrace { rows })
}

/// Read and parse a trace CSV file.
pub fn parse_arrivals_file(path: &Path) -> Result<ArrivalTrace, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("无法读取 trace {}：{error}", path.display()))?;
    parse_arrivals_csv(&text).map_err(|error| format!("{}：{error}", path.display()))
}

#[derive(Clone, Debug)]
pub struct ReplayOptions {
    /// Ticker phases (ms, each < 20) tried independently; default 0/5/10/15.
    pub phases_ms: Vec<u16>,
    /// Extra virtual time after the last arrival to drain the buffer, ms.
    /// The replay stops earlier as soon as every row has been pushed and the
    /// buffer is empty, so the tail never manufactures extra PLC/resync after
    /// the trace has finished.
    pub tail_ms: u64,
}

impl Default for ReplayOptions {
    fn default() -> Self {
        Self {
            phases_ms: vec![0, 5, 10, 15],
            tail_ms: 2000,
        }
    }
}

/// Counters from one replay; all are `JitterStats` fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplayCounts {
    pub played: u64,
    pub late: u64,
    pub plc: u64,
    pub fec: u64,
    pub resync: u64,
    pub overflow: u64,
    pub decode_errors: u64,
    pub new_segments: u64,
    pub silence_ticks: u64,
    pub duplicates: u64,
    /// PLC at the segment tail (empty frontier) vs mid-segment (later packets exist).
    pub plc_tail: u64,
    pub plc_mid: u64,
    /// Seq-jump warm-up exclusion statistics.
    pub warmup_skipped: u64,
    pub warmup_late: u64,
    pub warmup_delay_over_100ms: u64,
    pub warmup_flagged: u64,
    pub speech_ends: u64,
    pub end_grace_resumes: u64,
    /// 4a catch-up counters.
    pub catchup_activations: u64,
    pub catchup_dropped_frames: u64,
    pub catchup_emergency_events: u64,
    pub catchup_emergency_dropped_frames: u64,
}

impl ReplayCounts {
    fn max_with(&mut self, other: &ReplayCounts) {
        self.played = self.played.max(other.played);
        self.late = self.late.max(other.late);
        self.plc = self.plc.max(other.plc);
        self.fec = self.fec.max(other.fec);
        self.resync = self.resync.max(other.resync);
        self.overflow = self.overflow.max(other.overflow);
        self.decode_errors = self.decode_errors.max(other.decode_errors);
        self.new_segments = self.new_segments.max(other.new_segments);
        self.silence_ticks = self.silence_ticks.max(other.silence_ticks);
        self.duplicates = self.duplicates.max(other.duplicates);
        self.plc_tail = self.plc_tail.max(other.plc_tail);
        self.plc_mid = self.plc_mid.max(other.plc_mid);
        self.warmup_skipped = self.warmup_skipped.max(other.warmup_skipped);
        self.warmup_late = self.warmup_late.max(other.warmup_late);
        self.warmup_delay_over_100ms = self
            .warmup_delay_over_100ms
            .max(other.warmup_delay_over_100ms);
        self.warmup_flagged = self.warmup_flagged.max(other.warmup_flagged);
        self.speech_ends = self.speech_ends.max(other.speech_ends);
        self.end_grace_resumes = self.end_grace_resumes.max(other.end_grace_resumes);
        self.catchup_activations = self.catchup_activations.max(other.catchup_activations);
        self.catchup_dropped_frames = self
            .catchup_dropped_frames
            .max(other.catchup_dropped_frames);
        self.catchup_emergency_events = self
            .catchup_emergency_events
            .max(other.catchup_emergency_events);
        self.catchup_emergency_dropped_frames = self
            .catchup_emergency_dropped_frames
            .max(other.catchup_emergency_dropped_frames);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReplayPhaseSummary {
    pub phase_ms: u16,
    pub target_ms_p50: u32,
    pub target_ms_p95: u32,
    pub target_ms_max: u32,
    pub target_ms_mean: f32,
    /// Maximum target over the whole phase timeline (includes the drain tail).
    pub target_ms_worst: u32,
    /// Spike episodes: target above `baseline p50 + 20 ms`.
    pub spike_count: u32,
    pub spike_unresolved: u32,
    pub spike_unresolved_max_ms: u32,
    /// Time from the target peak of a spike episode back to `baseline + 20 ms`.
    pub spike_fallback_max_ms: u32,
    pub spike_fallback_median_ms: u32,
    /// Cumulative time with `buffered_ms > target_ms + 100`.
    pub over_target_plus_100_ms: u64,
    /// Longest single backlog episode: first tick with buffered > target until
    /// the first later tick with buffered <= target.
    pub max_backlog_ms: u64,
    /// Backlog episodes still open when the replay ended.
    pub backlog_unresolved: u32,
    pub counts: ReplayCounts,
}

/// Result for one slot and one config. `worst` is the per-field maximum over
/// the ticker phases (conservative for guardrails); target percentiles/mean
/// pool all target samples from every phase within `[first_arrival,
/// last_arrival]`; `target_ms_worst` and spike recovery also cover the drain
/// tail. Spike baseline is the pooled target p50, threshold baseline + 20 ms.
#[derive(Clone, Debug, PartialEq)]
pub struct ReplaySummary {
    pub slot: u8,
    pub packets: usize,
    pub span_ms: u64,
    pub phases: Vec<ReplayPhaseSummary>,
    pub target_ms_p50: u32,
    pub target_ms_p95: u32,
    pub target_ms_max: u32,
    pub target_ms_mean: f32,
    pub target_ms_worst: u32,
    pub spike_count: u32,
    pub spike_unresolved: u32,
    pub spike_unresolved_max_ms: u32,
    pub spike_fallback_max_ms: u32,
    pub spike_fallback_median_ms: u32,
    pub over_target_plus_100_ms: u64,
    pub max_backlog_ms: u64,
    pub backlog_unresolved: u32,
    pub worst: ReplayCounts,
}

fn percentile(sorted: &[u32], fraction: f64) -> u32 {
    if sorted.is_empty() {
        return 0;
    }
    let index = ((sorted.len() - 1) as f64 * fraction).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

fn median_from_sorted(sorted: &[u32]) -> u32 {
    if sorted.is_empty() {
        return 0;
    }
    let middle = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[middle]
    } else {
        (sorted[middle - 1] + sorted[middle]) / 2
    }
}

#[derive(Default)]
struct SpikeStats {
    count: u32,
    unresolved: u32,
    unresolved_max_ms: u32,
    fallback_max_ms: u32,
    fallback_median_ms: u32,
    fallbacks: Vec<u32>,
}

/// Spike episodes are maximal runs of ticks with `target > baseline + 20 ms`.
/// Recovery is measured from the episode's peak tick to the first later tick
/// at or below that threshold. If the trace ends first, the episode is counted
/// as unresolved and excluded from the fallback max/median; its observed
/// high-target duration (peak → last tick) is tracked in `unresolved_max_ms`.
fn spike_stats(timeline: &[(u64, u32)], baseline: u32) -> SpikeStats {
    let threshold = baseline.saturating_add(FRAME_MS);
    let mut stats = SpikeStats::default();
    let mut index = 0usize;
    while index < timeline.len() {
        if timeline[index].1 <= threshold {
            index += 1;
            continue;
        }
        let start = index;
        while index < timeline.len() && timeline[index].1 > threshold {
            index += 1;
        }
        let end = index;
        let mut peak = start;
        for candidate in (start + 1)..end {
            if timeline[candidate].1 > timeline[peak].1 {
                peak = candidate;
            }
        }
        let peak_time = timeline[peak].0;
        let recovery = (end..timeline.len()).find(|&i| timeline[i].1 <= threshold);
        match recovery {
            Some(i) => {
                let time = timeline[i].0;
                let fallback_ms = (time.saturating_sub(peak_time) / 1000) as u32;
                stats.count += 1;
                stats.fallbacks.push(fallback_ms);
            }
            None => {
                stats.unresolved += 1;
                let last = timeline.last().map_or(peak_time, |(time, _)| *time);
                let duration_ms = (last.saturating_sub(peak_time) / 1000) as u32;
                stats.unresolved_max_ms = stats.unresolved_max_ms.max(duration_ms);
                stats.count += 1;
            }
        }
    }
    if !stats.fallbacks.is_empty() {
        let mut sorted = stats.fallbacks.clone();
        sorted.sort_unstable();
        stats.fallback_max_ms = *sorted.last().unwrap_or(&0);
        stats.fallback_median_ms = median_from_sorted(&sorted);
    }
    stats
}

struct RawPhase {
    phase_ms: u16,
    targets: Vec<u32>,
    timeline: Vec<(u64, u32)>,
    over_target_plus_100_ms: u64,
    max_backlog_ms: u64,
    backlog_unresolved: u32,
    counts: ReplayCounts,
}

fn replay_slot(
    rows: &[ArrivalRow],
    slot: u8,
    config: &JitterConfig,
    options: &ReplayOptions,
) -> ReplaySummary {
    let first_arrival = rows.first().map_or(0, |row| row.arrival_us);
    let last_arrival = rows.last().map_or(0, |row| row.arrival_us);
    let mut all_targets: Vec<u32> = Vec::new();
    let mut all_target_sum = 0u64;
    let mut raw_phases: Vec<RawPhase> = Vec::new();
    let mut worst = ReplayCounts::default();
    for &phase_ms in &options.phases_ms {
        let base = Instant::now();
        let mut jitter = JitterBuffer::with_config(config.clone());
        let mut decoder = match VoiceDecoder::new() {
            Ok(decoder) => decoder,
            Err(_) => continue,
        };
        let mut next = 0usize;
        let mut targets: Vec<u32> = Vec::new();
        let mut timeline: Vec<(u64, u32)> = Vec::new();
        let mut over_target_plus_100_ms = 0u64;
        let mut max_backlog_ms = 0u64;
        let mut backlog_unresolved = 0u32;
        let mut backlog_start_us: Option<u64> = None;
        // Phases are milliseconds; arrivals and the tick step are microseconds.
        let tick_step_us = u64::from(FRAME_MS) * 1000;
        let mut t_us = u64::from(phase_ms) * 1000;
        let mut last_tick_us = t_us;
        // `arrival_us` is microseconds; `tail_ms` is milliseconds.
        let end_us = last_arrival.saturating_add(options.tail_ms.saturating_mul(1000));
        while t_us <= end_us {
            while next < rows.len() && rows[next].arrival_us <= t_us {
                let row = &rows[next];
                jitter.push(
                    JitterPacket {
                        seq: row.seq,
                        epoch: row.epoch,
                        ts: row.ts,
                        opus: row.payload.clone(),
                    },
                    base + Duration::from_micros(row.arrival_us),
                );
                next += 1;
            }
            let _ = jitter.tick(base + Duration::from_micros(t_us), &mut decoder);
            let target_now = jitter.target_delay_ms();
            let buffered_now = jitter.buffered_packets();
            if t_us >= first_arrival {
                let buffered_ms = buffered_now as u64 * u64::from(FRAME_MS);
                let target_ms = u64::from(target_now);
                if buffered_ms > target_ms + 100 {
                    over_target_plus_100_ms += u64::from(FRAME_MS);
                }
                if buffered_ms > target_ms {
                    if backlog_start_us.is_none() {
                        backlog_start_us = Some(t_us);
                    }
                } else if let Some(start) = backlog_start_us.take() {
                    max_backlog_ms = max_backlog_ms.max(t_us.saturating_sub(start) / 1000);
                }
            }
            last_tick_us = t_us;
            if t_us >= first_arrival && t_us <= last_arrival {
                targets.push(target_now);
            }
            if t_us >= first_arrival {
                timeline.push((t_us, target_now));
            }
            if next >= rows.len() && jitter.buffered_packets() == 0 {
                // Everything in the trace has been pushed and played/concealed;
                // do not add end-of-trace PLC/resync by ticking into the tail.
                break;
            }
            t_us = t_us.saturating_add(tick_step_us);
        }
        if let Some(start) = backlog_start_us {
            backlog_unresolved += 1;
            max_backlog_ms = max_backlog_ms.max(last_tick_us.saturating_sub(start) / 1000);
        }
        let stats = jitter.stats();
        let counts = ReplayCounts {
            played: stats.played,
            late: stats.late,
            plc: stats.plc_frames,
            fec: stats.fec_recovered,
            resync: stats.resyncs,
            overflow: stats.overflow_dropped,
            decode_errors: stats.decode_errors,
            new_segments: stats.new_segments,
            silence_ticks: stats.silence_ticks,
            duplicates: stats.duplicates,
            plc_tail: stats.plc_tail_frames,
            plc_mid: stats.plc_mid_frames,
            warmup_skipped: stats.warmup_skipped,
            warmup_late: stats.warmup_late,
            warmup_delay_over_100ms: stats.warmup_delay_over_100ms,
            warmup_flagged: stats.warmup_flagged,
            speech_ends: stats.speech_ends,
            end_grace_resumes: stats.end_grace_resumes,
            catchup_activations: stats.catchup_activations,
            catchup_dropped_frames: stats.catchup_dropped_frames,
            catchup_emergency_events: stats.catchup_emergency_events,
            catchup_emergency_dropped_frames: stats.catchup_emergency_dropped_frames,
        };
        worst.max_with(&counts);
        all_target_sum += targets.iter().map(|&value| u64::from(value)).sum::<u64>();
        all_targets.extend(targets.iter().copied());
        raw_phases.push(RawPhase {
            phase_ms,
            targets,
            timeline,
            over_target_plus_100_ms,
            max_backlog_ms,
            backlog_unresolved,
            counts,
        });
    }
    all_targets.sort_unstable();
    let baseline = percentile(&all_targets, 0.50);
    let mut phase_summaries: Vec<ReplayPhaseSummary> = Vec::new();
    let mut pooled_fallbacks: Vec<u32> = Vec::new();
    let mut summary_spike_count = 0u32;
    let mut summary_unresolved = 0u32;
    let mut summary_unresolved_max = 0u32;
    let mut summary_fallback_max = 0u32;
    let mut summary_over_target_100 = 0u64;
    let mut summary_max_backlog = 0u64;
    let mut summary_backlog_unresolved = 0u32;
    for raw in raw_phases {
        let mut sorted = raw.targets.clone();
        sorted.sort_unstable();
        let mean = if raw.targets.is_empty() {
            0.0
        } else {
            raw.targets.iter().map(|&value| value as f64).sum::<f64>() as f32
                / raw.targets.len() as f32
        };
        let target_worst = raw
            .timeline
            .iter()
            .map(|(_, target)| *target)
            .max()
            .unwrap_or(0);
        let spikes = spike_stats(&raw.timeline, baseline);
        pooled_fallbacks.extend(spikes.fallbacks.iter().copied());
        summary_spike_count = summary_spike_count.max(spikes.count);
        summary_unresolved = summary_unresolved.max(spikes.unresolved);
        summary_unresolved_max = summary_unresolved_max.max(spikes.unresolved_max_ms);
        summary_fallback_max = summary_fallback_max.max(spikes.fallback_max_ms);
        summary_over_target_100 = summary_over_target_100.max(raw.over_target_plus_100_ms);
        summary_max_backlog = summary_max_backlog.max(raw.max_backlog_ms);
        summary_backlog_unresolved = summary_backlog_unresolved.max(raw.backlog_unresolved);
        phase_summaries.push(ReplayPhaseSummary {
            phase_ms: raw.phase_ms,
            target_ms_p50: percentile(&sorted, 0.50),
            target_ms_p95: percentile(&sorted, 0.95),
            target_ms_max: sorted.last().copied().unwrap_or(0),
            target_ms_mean: mean,
            target_ms_worst: target_worst,
            spike_count: spikes.count,
            spike_unresolved: spikes.unresolved,
            spike_unresolved_max_ms: spikes.unresolved_max_ms,
            spike_fallback_max_ms: spikes.fallback_max_ms,
            spike_fallback_median_ms: spikes.fallback_median_ms,
            over_target_plus_100_ms: raw.over_target_plus_100_ms,
            max_backlog_ms: raw.max_backlog_ms,
            backlog_unresolved: raw.backlog_unresolved,
            counts: raw.counts,
        });
    }
    pooled_fallbacks.sort_unstable();
    let target_mean = if all_targets.is_empty() {
        0.0
    } else {
        all_target_sum as f32 / all_targets.len() as f32
    };
    let summary_target_worst = phase_summaries
        .iter()
        .map(|phase| phase.target_ms_worst)
        .max()
        .unwrap_or(0);
    ReplaySummary {
        slot,
        packets: rows.len(),
        span_ms: last_arrival.saturating_sub(first_arrival).div_ceil(1000),
        phases: phase_summaries,
        target_ms_p50: percentile(&all_targets, 0.50),
        target_ms_p95: percentile(&all_targets, 0.95),
        target_ms_max: all_targets.last().copied().unwrap_or(0),
        target_ms_mean: target_mean,
        target_ms_worst: summary_target_worst,
        spike_count: summary_spike_count,
        spike_unresolved: summary_unresolved,
        spike_unresolved_max_ms: summary_unresolved_max,
        spike_fallback_max_ms: summary_fallback_max,
        spike_fallback_median_ms: median_from_sorted(&pooled_fallbacks),
        over_target_plus_100_ms: summary_over_target_100,
        max_backlog_ms: summary_max_backlog,
        backlog_unresolved: summary_backlog_unresolved,
        worst,
    }
}

/// Replay every slot in the trace through a fresh jitter buffer for each
/// config and each ticker phase.
pub fn replay_trace(
    trace: &ArrivalTrace,
    config: &JitterConfig,
    options: &ReplayOptions,
) -> Result<Vec<ReplaySummary>, String> {
    config.validate()?;
    if options.phases_ms.is_empty() {
        return Err("--phases 不能为空".into());
    }
    for &phase in &options.phases_ms {
        if phase >= FRAME_MS as u16 {
            return Err(format!(
                "相位必须在 0..{} ms 之间（得到 {phase}）",
                FRAME_MS
            ));
        }
    }
    if trace.rows.is_empty() {
        return Err("trace 没有数据行".into());
    }
    let mut by_slot: BTreeMap<u8, Vec<ArrivalRow>> = BTreeMap::new();
    for row in &trace.rows {
        by_slot.entry(row.slot).or_default().push(row.clone());
    }
    Ok(by_slot
        .iter()
        .map(|(&slot, rows)| replay_slot(rows, slot, config, options))
        .collect())
}

/// Replay presets used by the experiment plan (ring-only groups are not
/// jitter presets; they have no JitterConfig change).
pub fn replay_presets() -> Vec<(&'static str, JitterConfig)> {
    let g0 = legacy_ewma_config();
    let n6 = JitterConfig::default();
    // N0–N5 stay target-only A/B presets (catch-up off), matching their
    // historical meaning; N6 is now the default and includes 4a catch-up.
    let no_catchup = CatchupConfig {
        enabled: false,
        ..CatchupConfig::default()
    };
    let n5 = JitterConfig {
        histogram_slow_forgetting: 0.9993,
        catchup: no_catchup.clone(),
        ..n6.clone()
    };
    let n0 = JitterConfig {
        histogram_quantile: 0.97,
        max_delay_ms: 200,
        histogram_slow_forgetting: 0.9993,
        catchup: no_catchup,
        ..n6.clone()
    };
    let c600 = JitterConfig {
        catchup: CatchupConfig {
            enabled: true,
            overflow_headroom_ms: 100,
            ..CatchupConfig::default()
        },
        ..n6.clone()
    };
    let c800 = JitterConfig {
        catchup: CatchupConfig {
            enabled: true,
            overflow_headroom_ms: 300,
            ..CatchupConfig::default()
        },
        ..n6.clone()
    };
    vec![
        ("G0", g0.clone()),
        (
            "G2",
            JitterConfig {
                base_delay_ms: 40,
                min_delay_ms: 40,
                ..g0.clone()
            },
        ),
        (
            "G3",
            JitterConfig {
                adaptive_factor: 1.5,
                ..g0.clone()
            },
        ),
        (
            "G4",
            JitterConfig {
                base_delay_ms: 40,
                min_delay_ms: 40,
                adaptive_factor: 1.5,
                ..g0.clone()
            },
        ),
        (
            "G5",
            JitterConfig {
                base_delay_ms: 40,
                min_delay_ms: 40,
                adaptive_factor: 1.0,
                ..g0
            },
        ),
        ("N0", n0.clone()),
        (
            "N2",
            JitterConfig {
                histogram_fast_forgetting: 0.0,
                ..n0.clone()
            },
        ),
        (
            "N3",
            JitterConfig {
                histogram_quantile: 0.95,
                ..n0.clone()
            },
        ),
        (
            "N4",
            JitterConfig {
                warmup_packets: 0,
                end_grace_ms: 0,
                ..n0
            },
        ),
        // N5 was the a1/b1 tuning candidate (q=0.95, max=120, slow=0.9993).
        ("N5", n5.clone()),
        // N6 is the approved default: q=0.95, max=120, slow=0.999, plus the
        // default-on 4a catch-up (300 ms headroom).
        ("N6", n6),
        // 4a catch-up soft-cap sweep: C600 = 600 ms (100 ms headroom);
        // C800 = 800 ms (300 ms headroom) is kept as an alias of N6.
        ("C600", c600),
        ("C800", c800),
    ]
}

/// Parse a compact config override such as
/// `base=40,min=40,factor=1.5,smoothing=16,max=200` on top of the defaults.
/// Every value is validated (see [`JitterConfig::validate`]).
fn parse_switch(key: &str, value: &str) -> Result<bool, String> {
    match value.to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Ok(true),
        "off" | "false" | "0" | "no" => Ok(false),
        _ => Err(format!("--config {key} 需为 on/off（得到 `{value}`）")),
    }
}

pub fn parse_config_spec(spec: &str) -> Result<JitterConfig, String> {
    let mut config = JitterConfig::default();
    for item in spec.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let (key, value) = item
            .split_once('=')
            .ok_or_else(|| format!("--config 项应为 key=value：`{item}`"))?;
        let (key, value) = (key.trim(), value.trim());
        match key {
            "base" | "base_ms" | "base_delay_ms" => {
                config.base_delay_ms = value
                    .parse()
                    .map_err(|_| format!("--config base 不是整数：`{value}`"))?
            }
            "min" | "min_ms" | "min_delay_ms" => {
                config.min_delay_ms = value
                    .parse()
                    .map_err(|_| format!("--config min 不是整数：`{value}`"))?
            }
            "max" | "max_ms" | "max_delay_ms" => {
                config.max_delay_ms = value
                    .parse()
                    .map_err(|_| format!("--config max 不是整数：`{value}`"))?
            }
            "factor" | "adaptive" | "adaptive_factor" => {
                config.adaptive_factor = value
                    .parse()
                    .map_err(|_| format!("--config factor 不是数字：`{value}`"))?
            }
            "smoothing" | "jitter_smoothing" => {
                config.jitter_smoothing = value
                    .parse()
                    .map_err(|_| format!("--config smoothing 不是数字：`{value}`"))?
            }
            "target" | "target_mode" => match value.to_ascii_lowercase().as_str() {
                "ewma" => config.target_mode = TargetMode::Ewma,
                "hist" | "histogram" => config.target_mode = TargetMode::Histogram,
                _ => {
                    return Err(format!(
                        "--config target 需为 ewma 或 hist（得到 `{value}`）"
                    ));
                }
            },
            "quantile" | "q" => {
                config.histogram_quantile = value
                    .parse()
                    .map_err(|_| format!("--config quantile 不是数字：`{value}`"))?
            }
            "slow" | "slow_forgetting" | "histogram_slow_forgetting" => {
                config.histogram_slow_forgetting = value
                    .parse()
                    .map_err(|_| format!("--config slow 不是数字：`{value}`"))?
            }
            "fast" | "fast_forgetting" | "histogram_fast_forgetting" => {
                config.histogram_fast_forgetting = value
                    .parse()
                    .map_err(|_| format!("--config fast 不是数字：`{value}`"))?
            }
            "min_packets" | "hist_min" | "histogram_min_packets" => {
                config.histogram_min_packets = value
                    .parse()
                    .map_err(|_| format!("--config min_packets 不是整数：`{value}`"))?
            }
            "warmup" | "warmup_packets" => {
                config.warmup_packets = value
                    .parse()
                    .map_err(|_| format!("--config warmup 不是整数：`{value}`"))?
            }
            "jump" | "warmup_jump_frames" | "seq_jump" => {
                config.warmup_jump_frames = value
                    .parse()
                    .map_err(|_| format!("--config jump 不是整数：`{value}`"))?
            }
            "end_grace" | "end_grace_ms" => {
                config.end_grace_ms = value
                    .parse()
                    .map_err(|_| format!("--config end_grace 不是整数：`{value}`"))?
            }
            "catchup" => config.catchup.enabled = parse_switch("catchup", value)?,
            "headroom" | "headroom_ms" | "catchup_headroom_ms" => {
                config.catchup.overflow_headroom_ms = value
                    .parse()
                    .map_err(|_| format!("--config headroom 不是整数：`{value}`"))?
            }
            "trigger" | "trigger_ms" | "catchup_trigger_ms" => {
                config.catchup.trigger_excess_ms = value
                    .parse()
                    .map_err(|_| format!("--config trigger 不是整数：`{value}`"))?
            }
            "stop" | "stop_ms" | "catchup_stop_ms" => {
                config.catchup.stop_excess_ms = value
                    .parse()
                    .map_err(|_| format!("--config stop 不是整数：`{value}`"))?
            }
            "confirm" | "confirm_ticks" => {
                config.catchup.confirm_ticks = value
                    .parse()
                    .map_err(|_| format!("--config confirm 不是整数：`{value}`"))?
            }
            "cooldown" | "cooldown_ms" => {
                config.catchup.cooldown_ms = value
                    .parse()
                    .map_err(|_| format!("--config cooldown 不是整数：`{value}`"))?
            }
            "low_dbfs" | "low_energy_dbfs" => {
                config.catchup.low_energy_dbfs = value
                    .parse()
                    .map_err(|_| format!("--config low_dbfs 不是数字：`{value}`"))?
            }
            "emergency" => config.catchup.emergency_enabled = parse_switch("emergency", value)?,
            "emergency_excess" | "emergency_excess_ms" => {
                config.catchup.emergency_excess_ms = value
                    .parse()
                    .map_err(|_| format!("--config emergency_excess 不是整数：`{value}`"))?
            }
            "emergency_hold" | "emergency_hold_ms" => {
                config.catchup.emergency_hold_ms = value
                    .parse()
                    .map_err(|_| format!("--config emergency_hold 不是整数：`{value}`"))?
            }
            other => {
                return Err(format!(
                    "--config 未知键 `{other}`（可用 base/min/max/factor/smoothing/target/quantile/slow/fast/min_packets/warmup/jump/end_grace/catchup/headroom/trigger/stop/confirm/cooldown/low_dbfs/emergency/emergency_excess/emergency_hold）"
                ));
            }
        }
    }
    config.validate()?;
    Ok(config)
}

/// Short human-readable config label used by the replay table.
pub fn describe_config(config: &JitterConfig) -> String {
    match config.target_mode {
        TargetMode::Ewma => {
            let mut label = format!(
                "ewma base={} min={} max={} factor={} smoothing={}",
                config.base_delay_ms,
                config.min_delay_ms,
                config.max_delay_ms,
                config.adaptive_factor,
                config.jitter_smoothing
            );
            if config.warmup_packets > 0 {
                label.push_str(&format!(
                    " warmup={} jump={}",
                    config.warmup_packets, config.warmup_jump_frames
                ));
            }
            if config.end_grace_ms > 0 {
                label.push_str(&format!(" end_grace={}", config.end_grace_ms));
            }
            label
        }
        TargetMode::Histogram => {
            let mut label = format!(
                "hist q={} slow={} fast={} minpk={} base={} min={} max={} warmup={}/jump={} end_grace={}",
                config.histogram_quantile,
                config.histogram_slow_forgetting,
                config.histogram_fast_forgetting,
                config.histogram_min_packets,
                config.base_delay_ms,
                config.min_delay_ms,
                config.max_delay_ms,
                config.warmup_packets,
                config.warmup_jump_frames,
                config.end_grace_ms
            );
            if config.catchup.enabled {
                let c = &config.catchup;
                label.push_str(&format!(
                    " catchup trig={}/stop={}/cd={}/low={:.0}dB/headroom={}/em={}({}/{})",
                    c.trigger_excess_ms,
                    c.stop_excess_ms,
                    c.cooldown_ms,
                    c.low_energy_dbfs,
                    c.overflow_headroom_ms,
                    if c.emergency_enabled { "on" } else { "off" },
                    c.emergency_excess_ms,
                    c.emergency_hold_ms
                ));
            }
            label
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{FRAME_SAMPLES, VoiceEncoder};

    fn opus_payload() -> Vec<u8> {
        let mut encoder = VoiceEncoder::new().expect("encoder");
        let mut frame = [0i16; FRAME_SAMPLES];
        for (i, sample) in frame.iter_mut().enumerate() {
            *sample = ((i as f32 * 0.08).sin() * 2000.0) as i16;
        }
        encoder.encode(&frame).expect("encode tone")
    }

    fn make_rows(
        count: usize,
        delay_from: usize,
        delay_to: usize,
        delay_ms: u64,
    ) -> Vec<ArrivalRow> {
        let payload = opus_payload();
        (0..count)
            .map(|seq| ArrivalRow {
                arrival_us: seq as u64 * 20_000
                    + if (delay_from..=delay_to).contains(&seq) {
                        delay_ms * 1000
                    } else {
                        0
                    },
                seq: seq as u16,
                ts: seq as u32 * 960,
                epoch: 0,
                slot: 1,
                payload: payload.clone(),
            })
            .collect()
    }

    fn csv_for(rows: &[ArrivalRow]) -> String {
        let mut text = String::from("# ycall arrival trace v1\n");
        text.push_str(ARRIVAL_CSV_HEADER);
        text.push('\n');
        for row in rows {
            text.push_str(&row.to_csv_line());
            text.push('\n');
        }
        text
    }

    #[test]
    fn csv_roundtrip_preserves_every_column_and_payload() {
        let rows = make_rows(3, 1, 1, 0);
        let text = csv_for(&rows);
        let trace = parse_arrivals_csv(&text).expect("parse");
        assert_eq!(trace.rows, rows);
        assert_eq!(trace.slots(), vec![1]);
        for (row, expected) in trace.rows.iter().zip(&rows) {
            assert_eq!(row.payload, expected.payload);
            assert_eq!(row.payload.len(), opus_payload().len());
        }
        // `for_slot` filters and keeps the order.
        assert_eq!(trace.for_slot(Some(1)).rows.len(), 3);
        assert!(trace.for_slot(Some(9)).rows.is_empty());
    }

    #[test]
    fn csv_parser_rejects_bad_header_rows_lengths_and_order() {
        let rows = make_rows(3, 0, 0, 0);
        let good = csv_for(&rows);
        assert!(parse_arrivals_csv(&good).is_ok());
        assert!(parse_arrivals_csv(&good.replace(ARRIVAL_CSV_HEADER, "bad,header")).is_err());
        assert!(parse_arrivals_csv("# only a comment\n").is_err());

        // wrong column count
        let short = good.lines().last().unwrap().rsplit_once(',').unwrap().0;
        assert!(parse_arrivals_csv(&format!("{ARRIVAL_CSV_HEADER}\n{short}\n")).is_err());

        // len mismatch
        let bad_len = ArrivalRow {
            payload: vec![1, 2, 3],
            ..rows[0].clone()
        }
        .to_csv_line()
        .replacen(",3,1,", ",9,1,", 1);
        assert!(parse_arrivals_csv(&format!("{ARRIVAL_CSV_HEADER}\n{bad_len}\n")).is_err());

        // bad base64
        let bad_b64 = ArrivalRow {
            payload: vec![],
            ..rows[0].clone()
        }
        .to_csv_line()
        .replace(",0,1,", ",0,1,@@@");
        assert!(parse_arrivals_csv(&format!("{ARRIVAL_CSV_HEADER}\n{bad_b64}\n")).is_err());

        // decreasing arrival_us
        let mut decreasing = rows.clone();
        decreasing[2].arrival_us = 0;
        assert!(parse_arrivals_csv(&csv_for(&decreasing)).is_err());
    }

    #[test]
    fn clean_trace_replays_deterministically_with_four_phases() {
        let rows = make_rows(60, 0, 0, 0);
        let trace = ArrivalTrace { rows };
        let options = ReplayOptions {
            tail_ms: 600,
            ..ReplayOptions::default()
        };
        let first = replay_trace(&trace, &JitterConfig::default(), &options).unwrap();
        let second = replay_trace(&trace, &JitterConfig::default(), &options).unwrap();
        assert_eq!(first, second, "virtual-clock replay must be deterministic");
        assert_eq!(first.len(), 1);
        let summary = &first[0];
        assert_eq!(summary.slot, 1);
        assert_eq!(summary.packets, 60);
        assert_eq!(summary.span_ms, 59 * 20);
        assert_eq!(summary.phases.len(), 4);
        assert_eq!(summary.worst.late, 0);
        assert_eq!(summary.worst.plc, 0);
        assert_eq!(summary.worst.resync, 0);
        assert_eq!(summary.worst.decode_errors, 0);
        assert_eq!(summary.worst.played, 60);
        assert_eq!(summary.worst.overflow, 0);
        assert_eq!(summary.target_ms_p50, 60);
        assert_eq!(summary.target_ms_p95, 60);
        assert_eq!(summary.target_ms_max, 60);
    }

    #[test]
    fn lower_base_misses_a_delayed_burst_that_the_default_absorbs() {
        // Five packets (seq 20..24) are delayed 50 ms while later packets
        // overtake them; the trace is sorted by arrival time. The default
        // 60 ms base still plays them on their due tick; a 40 ms base already
        // moved its next expected sequence past them (late + PLC).
        let mut rows = make_rows(60, 20, 24, 50);
        rows.sort_by_key(|row| (row.arrival_us, row.seq));
        assert!(
            rows.windows(2)
                .all(|pair| pair[0].arrival_us <= pair[1].arrival_us)
        );
        let trace = ArrivalTrace { rows };
        let options = ReplayOptions {
            tail_ms: 600,
            ..ReplayOptions::default()
        };
        let legacy = legacy_ewma_config();
        let default = replay_trace(&trace, &legacy, &options).unwrap();
        let low = replay_trace(
            &trace,
            &JitterConfig {
                base_delay_ms: 40,
                min_delay_ms: 40,
                ..legacy
            },
            &options,
        )
        .unwrap();
        let default = &default[0];
        let low = &low[0];
        assert_eq!(
            default.worst.late, 0,
            "default base=60 absorbs 50 ms: {default:?}"
        );
        assert_eq!(default.worst.plc, 0, "default base=60: {default:?}");
        assert!(low.worst.late > 0, "base=40 must see late packets: {low:?}");
        assert!(low.worst.plc > 0, "base=40 must conceal: {low:?}");
        assert!(low.target_ms_p50 < default.target_ms_p50);
        assert_eq!(low.worst.decode_errors, 0);
        assert_eq!(low.worst.resync, 0, "only 5 frames / max_conceal 5");
    }

    #[test]
    fn config_specs_and_presets_validate() {
        let cfg =
            parse_config_spec("target=ewma,base=40,min=40,factor=1.5,smoothing=8,max=200").unwrap();
        assert_eq!(cfg.base_delay_ms, 40);
        assert_eq!(cfg.min_delay_ms, 40);
        assert_eq!(cfg.adaptive_factor, 1.5);
        assert_eq!(cfg.jitter_smoothing, 8.0);
        assert_eq!(cfg.max_delay_ms, 200);
        // defaults untouched
        let default = parse_config_spec("").unwrap();
        assert_eq!(default.base_delay_ms, 60);
        assert_eq!(default.adaptive_factor, 2.0);
        assert_eq!(default.target_mode, TargetMode::Histogram);
        assert_eq!(default.histogram_quantile, 0.95);
        assert_eq!(default.histogram_slow_forgetting, 0.999);
        assert_eq!(default.max_delay_ms, 120);
        assert_eq!(default.warmup_packets, 4);
        assert_eq!(default.end_grace_ms, 60);
        assert!(default.catchup.enabled, "catch-up is default on");
        assert!(!parse_config_spec("catchup=off").unwrap().catchup.enabled);
        // invalid: min > base; factor out of range; unknown key
        assert!(parse_config_spec("base=40,min=60").is_err());
        assert!(parse_config_spec("factor=9").is_err());
        assert!(parse_config_spec("bogus=1").is_err());
        for (name, preset) in replay_presets() {
            preset
                .validate()
                .unwrap_or_else(|error| panic!("{name}: {error}"));
        }
        assert!(describe_config(&cfg).contains("factor=1.5"));
    }

    #[test]
    fn n_presets_set_the_approved_new_defaults_and_differ_as_expected() {
        let presets = replay_presets();
        let get = |name: &str| {
            presets
                .iter()
                .find(|(candidate, _)| *candidate == name)
                .map(|(_, config)| config.clone())
                .unwrap_or_else(|| panic!("missing preset {name}"))
        };
        let n0 = get("N0");
        assert_eq!(n0.target_mode, TargetMode::Histogram);
        assert_eq!(n0.histogram_quantile, 0.97);
        assert_eq!(n0.histogram_slow_forgetting, 0.9993);
        assert_eq!(n0.histogram_fast_forgetting, 0.99);
        assert_eq!(n0.histogram_min_packets, 100);
        assert_eq!((n0.warmup_packets, n0.warmup_jump_frames), (4, 5));
        assert_eq!(n0.end_grace_ms, 60);
        assert_eq!(
            (n0.base_delay_ms, n0.min_delay_ms, n0.max_delay_ms),
            (60, 60, 200)
        );
        assert!(
            !n0.catchup.enabled,
            "N0–N5 remain target-only presets with catch-up off"
        );

        let n2 = get("N2");
        assert_eq!(n2.histogram_fast_forgetting, 0.0);
        assert_eq!(n2.target_mode, TargetMode::Histogram);
        let n3 = get("N3");
        assert_eq!(n3.histogram_quantile, 0.95);
        let n4 = get("N4");
        assert_eq!((n4.warmup_packets, n4.end_grace_ms), (0, 0));
        assert_eq!(n4.target_mode, TargetMode::Histogram);
        let n5 = get("N5");
        assert_eq!(n5.histogram_quantile, 0.95);
        assert_eq!(n5.max_delay_ms, 120);
        assert_eq!(n5.histogram_fast_forgetting, 0.99);
        assert_eq!(n5.target_mode, TargetMode::Histogram);
        assert!(!n5.catchup.enabled);
        let n6 = get("N6");
        assert_eq!(n6.histogram_slow_forgetting, 0.999);
        assert_eq!(n6.histogram_quantile, 0.95);
        assert_eq!(n6.max_delay_ms, 120);
        assert_eq!(n6.histogram_fast_forgetting, 0.99);
        assert_eq!(
            (n6.warmup_packets, n6.warmup_jump_frames, n6.end_grace_ms),
            (4, 5, 60)
        );
        assert_eq!(n6, JitterConfig::default(), "N6 is the default");
        assert!(n6.catchup.enabled, "N6 default includes 4a catch-up");
        let n5 = get("N5");
        assert_eq!(n5.histogram_slow_forgetting, 0.9993);
        assert_eq!(n5.histogram_quantile, 0.95);
        assert_eq!(n5.max_delay_ms, 120);
        // C600/C800 are N6 + catch-up with 100/300 ms headroom.
        let c600 = get("C600");
        let c800 = get("C800");
        assert!(c600.catchup.enabled && c800.catchup.enabled);
        assert_eq!(c600.catchup.overflow_headroom_ms, 100);
        assert_eq!(c800.catchup.overflow_headroom_ms, 300);
        assert_eq!(c800, n6, "C800 is kept as an alias of the new N6 default");
        assert_eq!(c600.catchup.trigger_excess_ms, 80);
        assert_eq!(c600.catchup.stop_excess_ms, 40);
        assert_eq!(c600.catchup.cooldown_ms, 200);
        assert_eq!(c600.catchup.low_energy_dbfs, -40.0);
        assert!(c600.catchup.emergency_enabled);
        assert_eq!(c600.histogram_slow_forgetting, 0.999);
        assert_eq!(c600.max_delay_ms, 120);
        // G0 must remain the legacy EWMA default.
        let g0 = get("G0");
        assert_eq!(g0.target_mode, TargetMode::Ewma);
        assert_eq!(g0.max_delay_ms, 200);
        assert_eq!(g0.histogram_quantile, 0.97);
        assert_eq!(g0.histogram_slow_forgetting, 0.9993);
        assert_eq!(g0.warmup_packets, 0);
        assert_eq!(g0.end_grace_ms, 0);
        assert!(!g0.catchup.enabled, "G0 legacy keeps catch-up off");
    }

    #[test]
    fn histogram_config_spec_parses_all_new_knobs_and_rejects_bad_values() {
        let cfg = parse_config_spec(
            "target=hist,quantile=0.95,slow=0.9993,fast=0,warmup=4,jump=5,end_grace=60,min_packets=10",
        )
        .unwrap();
        assert_eq!(cfg.target_mode, TargetMode::Histogram);
        assert_eq!(cfg.histogram_quantile, 0.95);
        assert_eq!(cfg.histogram_slow_forgetting, 0.9993);
        assert_eq!(cfg.histogram_fast_forgetting, 0.0);
        assert_eq!((cfg.warmup_packets, cfg.warmup_jump_frames), (4, 5));
        assert_eq!(cfg.end_grace_ms, 60);
        assert_eq!(cfg.histogram_min_packets, 10);
        assert!(parse_config_spec("target=bogus").is_err());
        assert!(parse_config_spec("quantile=0.5").is_err());
        assert!(parse_config_spec("warmup=99").is_err());
        assert!(parse_config_spec("end_grace=999").is_err());
    }

    #[test]
    fn spike_stats_measure_peak_to_recovery_and_unresolved_episodes() {
        // baseline 60 → threshold 80. One spike: rises to 120, peaks at 200 at
        // 2 s, recovers at 4 s → fallback 2000 ms.
        let timeline = vec![
            (0, 60),
            (1_000_000, 120),
            (2_000_000, 200),
            (3_000_000, 100),
            (4_000_000, 60),
            (5_000_000, 60),
        ];
        let stats = spike_stats(&timeline, 60);
        assert_eq!(stats.count, 1);
        assert_eq!(stats.unresolved, 0);
        assert_eq!(stats.fallback_max_ms, 2000);
        assert_eq!(stats.fallback_median_ms, 2000);
        // Still high when the trace ends: unresolved, measured to the last tick.
        let timeline = vec![
            (0, 60),
            (1_000_000, 200),
            (2_000_000, 200),
            (3_000_000, 150),
        ];
        let stats = spike_stats(&timeline, 60);
        assert_eq!(stats.count, 1);
        assert_eq!(stats.unresolved, 1);
        assert_eq!(stats.unresolved_max_ms, 2000);
        assert_eq!(stats.fallback_max_ms, 0, "unresolved episodes are excluded");
        assert_eq!(stats.fallback_median_ms, 0);
        // No spike → zeros.
        let stats = spike_stats(&[(0, 60), (1_000_000, 80), (2_000_000, 60)], 60);
        assert_eq!((stats.count, stats.fallback_max_ms), (0, 0));
    }

    #[test]
    fn catchup_disabled_ignores_tuning_fields_and_keeps_no_catchup_baseline() {
        let mut rows = make_rows(40, 20, 24, 50);
        rows.sort_by_key(|row| (row.arrival_us, row.seq));
        let trace = ArrivalTrace { rows };
        let options = ReplayOptions {
            tail_ms: 600,
            ..ReplayOptions::default()
        };
        let default = JitterConfig::default();
        let no_catchup = JitterConfig {
            catchup: CatchupConfig {
                enabled: false,
                ..CatchupConfig::default()
            },
            ..default.clone()
        };
        let baseline = replay_trace(&trace, &no_catchup, &options).unwrap();
        // Even with non-default catch-up tuning fields, enabled=false must
        // keep the target-only baseline: no headroom, no drops, no counters.
        let off = JitterConfig {
            catchup: CatchupConfig {
                enabled: false,
                overflow_headroom_ms: 100,
                low_energy_dbfs: -10.0,
                emergency_enabled: false,
                ..CatchupConfig::default()
            },
            ..default
        };
        let disabled = replay_trace(&trace, &off, &options).unwrap();
        assert_eq!(baseline, disabled);
        let counts = disabled[0].worst;
        assert_eq!(counts.catchup_activations, 0);
        assert_eq!(counts.catchup_dropped_frames, 0);
        assert_eq!(counts.catchup_emergency_events, 0);
        assert_eq!(counts.catchup_emergency_dropped_frames, 0);
    }

    #[test]
    fn replay_reports_buffer_over_target_and_backlog_episode_metrics() {
        let payload = opus_payload();
        let mut rows: Vec<ArrivalRow> = (0..10u16)
            .map(|seq| ArrivalRow {
                arrival_us: 0,
                seq,
                ts: u32::from(seq) * 960,
                epoch: 0,
                slot: 1,
                payload: payload.clone(),
            })
            .collect();
        rows.extend((10..40u16).map(|seq| ArrivalRow {
            arrival_us: u64::from(seq - 9) * 20_000,
            seq,
            ts: u32::from(seq) * 960,
            epoch: 0,
            slot: 1,
            payload: payload.clone(),
        }));
        let trace = ArrivalTrace { rows };
        let options = ReplayOptions {
            tail_ms: 600,
            ..ReplayOptions::default()
        };
        let summary = &replay_trace(&trace, &JitterConfig::default(), &options).unwrap()[0];
        assert!(
            summary.over_target_plus_100_ms > 0,
            "burst buffers above target+100ms: {summary:?}"
        );
        assert!(summary.max_backlog_ms > 0, "{summary:?}");
        assert_eq!(summary.backlog_unresolved, 0);
        assert_eq!(
            summary.over_target_plus_100_ms,
            summary
                .phases
                .iter()
                .map(|phase| phase.over_target_plus_100_ms)
                .max()
                .unwrap()
        );
        assert_eq!(
            summary.max_backlog_ms,
            summary
                .phases
                .iter()
                .map(|phase| phase.max_backlog_ms)
                .max()
                .unwrap()
        );
    }

    #[test]
    fn catchup_headroom_600_and_800_reduce_burst_overflow() {
        // 35 high-energy frames all arrive at t=0: target-only N5 (catch-up off,
        // 25-frame hard cap) drops 10; C600 (30-frame soft cap) drops 5;
        // N6/C800 (40-frame soft cap) drops 0.
        let payload = opus_payload();
        let rows: Vec<ArrivalRow> = (0..35u16)
            .map(|seq| ArrivalRow {
                arrival_us: 0,
                seq,
                ts: u32::from(seq) * 960,
                epoch: 0,
                slot: 1,
                payload: payload.clone(),
            })
            .collect();
        let trace = ArrivalTrace { rows };
        let options = ReplayOptions {
            tail_ms: 600,
            ..ReplayOptions::default()
        };
        let presets = replay_presets();
        let get = |name: &str| {
            presets
                .iter()
                .find(|(candidate, _)| *candidate == name)
                .map(|(_, config)| config.clone())
                .unwrap()
        };
        let n5 = &replay_trace(&trace, &get("N5"), &options).unwrap()[0];
        let n6 = &replay_trace(&trace, &get("N6"), &options).unwrap()[0];
        let c600 = &replay_trace(&trace, &get("C600"), &options).unwrap()[0];
        let c800 = &replay_trace(&trace, &get("C800"), &options).unwrap()[0];
        assert!(!get("N5").catchup.enabled);
        assert_eq!(n5.worst.overflow, 10);
        assert_eq!(c600.worst.overflow, 5);
        assert_eq!(n6.worst.overflow, 0);
        assert_eq!(c800.worst.overflow, 0);
        assert_eq!(get("C800"), get("N6"));
        assert_eq!(c800.worst.catchup_dropped_frames, 0, "tone is high-energy");
        assert_eq!(c800.worst.catchup_emergency_events, 0);
        assert_eq!(c800.worst.decode_errors, 0);
        assert_eq!(c600.worst.decode_errors, 0);
        assert!(describe_config(&get("C600")).contains("headroom=100"));
        assert!(describe_config(&get("C800")).contains("headroom=300"));
    }

    #[test]
    fn catchup_config_spec_parses_switches_and_rejects_bad_values() {
        let cfg = parse_config_spec(
            "catchup=on,headroom=100,trigger=80,stop=40,confirm=1,cooldown=200,low_dbfs=-40,emergency=off,emergency_excess=240,emergency_hold=1000",
        )
        .unwrap();
        assert!(cfg.catchup.enabled);
        assert_eq!(cfg.catchup.overflow_headroom_ms, 100);
        assert_eq!(cfg.catchup.trigger_excess_ms, 80);
        assert_eq!(cfg.catchup.stop_excess_ms, 40);
        assert_eq!(cfg.catchup.cooldown_ms, 200);
        assert_eq!(cfg.catchup.low_energy_dbfs, -40.0);
        assert!(!cfg.catchup.emergency_enabled);
        assert_eq!(cfg.catchup.emergency_excess_ms, 240);
        assert_eq!(cfg.catchup.emergency_hold_ms, 1000);
        // Catch-up inherits the N6 default target settings.
        assert_eq!(cfg.histogram_quantile, 0.95);
        assert_eq!(cfg.max_delay_ms, 120);
        assert_eq!(
            cfg.catchup,
            CatchupConfig {
                enabled: true,
                overflow_headroom_ms: 100,
                emergency_enabled: false,
                ..CatchupConfig::default()
            }
        );
        assert!(parse_config_spec("catchup=maybe").is_err());
        assert!(
            parse_config_spec("headroom=110").is_err(),
            "must be 20 ms multiple"
        );
        assert!(parse_config_spec("trigger=20,stop=40").is_err());
        assert!(parse_config_spec("low_dbfs=-5").is_err());
        assert!(parse_config_spec("catchup=on,emergency=off").is_ok());
    }
}
