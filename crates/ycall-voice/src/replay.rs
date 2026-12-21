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
use crate::jitter::{FRAME_MS, JitterBuffer, JitterConfig, JitterPacket};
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
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplayPhaseSummary {
    pub phase_ms: u16,
    pub target_ms_p50: u32,
    pub target_ms_p95: u32,
    pub target_ms_max: u32,
    pub counts: ReplayCounts,
}

/// Result for one slot and one config. `worst` is the per-field maximum over
/// the ticker phases (conservative for guardrails); target percentiles pool
/// all target samples from every phase.
#[derive(Clone, Debug, PartialEq)]
pub struct ReplaySummary {
    pub slot: u8,
    pub packets: usize,
    pub span_ms: u64,
    pub phases: Vec<ReplayPhaseSummary>,
    pub target_ms_p50: u32,
    pub target_ms_p95: u32,
    pub target_ms_max: u32,
    pub worst: ReplayCounts,
}

fn percentile(sorted: &[u32], fraction: f64) -> u32 {
    if sorted.is_empty() {
        return 0;
    }
    let index = ((sorted.len() - 1) as f64 * fraction).round() as usize;
    sorted[index.min(sorted.len() - 1)]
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
    let mut phase_summaries: Vec<ReplayPhaseSummary> = Vec::new();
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
        // Phases are milliseconds; arrivals and the tick step are microseconds.
        let tick_step_us = u64::from(FRAME_MS) * 1000;
        let mut t_us = u64::from(phase_ms) * 1000;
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
            if t_us >= first_arrival && t_us <= last_arrival {
                targets.push(jitter.target_delay_ms());
            }
            if next >= rows.len() && jitter.buffered_packets() == 0 {
                // Everything in the trace has been pushed and played/concealed;
                // do not add end-of-trace PLC/resync by ticking into the tail.
                break;
            }
            t_us = t_us.saturating_add(tick_step_us);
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
        };
        worst.max_with(&counts);
        let mut sorted = targets.clone();
        sorted.sort_unstable();
        all_targets.extend(targets);
        phase_summaries.push(ReplayPhaseSummary {
            phase_ms,
            target_ms_p50: percentile(&sorted, 0.50),
            target_ms_p95: percentile(&sorted, 0.95),
            target_ms_max: sorted.last().copied().unwrap_or(0),
            counts,
        });
    }
    all_targets.sort_unstable();
    ReplaySummary {
        slot,
        packets: rows.len(),
        span_ms: last_arrival.saturating_sub(first_arrival).div_ceil(1000),
        phases: phase_summaries,
        target_ms_p50: percentile(&all_targets, 0.50),
        target_ms_p95: percentile(&all_targets, 0.95),
        target_ms_max: all_targets.last().copied().unwrap_or(0),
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
    let base = JitterConfig::default();
    vec![
        ("G0", base.clone()),
        (
            "G2",
            JitterConfig {
                base_delay_ms: 40,
                min_delay_ms: 40,
                ..base.clone()
            },
        ),
        (
            "G3",
            JitterConfig {
                adaptive_factor: 1.5,
                ..base.clone()
            },
        ),
        (
            "G4",
            JitterConfig {
                base_delay_ms: 40,
                min_delay_ms: 40,
                adaptive_factor: 1.5,
                ..base.clone()
            },
        ),
        (
            "G5",
            JitterConfig {
                base_delay_ms: 40,
                min_delay_ms: 40,
                adaptive_factor: 1.0,
                ..base.clone()
            },
        ),
    ]
}

/// Parse a compact config override such as
/// `base=40,min=40,factor=1.5,smoothing=16,max=200` on top of the defaults.
/// Every value is validated (see [`JitterConfig::validate`]).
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
            other => {
                return Err(format!(
                    "--config 未知键 `{other}`（可用 base/min/max/factor/smoothing）"
                ));
            }
        }
    }
    config.validate()?;
    Ok(config)
}

/// Short human-readable config label used by the replay table.
pub fn describe_config(config: &JitterConfig) -> String {
    format!(
        "base={} min={} max={} factor={} smoothing={}",
        config.base_delay_ms,
        config.min_delay_ms,
        config.max_delay_ms,
        config.adaptive_factor,
        config.jitter_smoothing
    )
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
        let default = replay_trace(&trace, &JitterConfig::default(), &options).unwrap();
        let low = replay_trace(
            &trace,
            &JitterConfig {
                base_delay_ms: 40,
                min_delay_ms: 40,
                ..JitterConfig::default()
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
        let cfg = parse_config_spec("base=40,min=40,factor=1.5,smoothing=8,max=200").unwrap();
        assert_eq!(cfg.base_delay_ms, 40);
        assert_eq!(cfg.min_delay_ms, 40);
        assert_eq!(cfg.adaptive_factor, 1.5);
        assert_eq!(cfg.jitter_smoothing, 8.0);
        assert_eq!(cfg.max_delay_ms, 200);
        // defaults untouched
        let default = parse_config_spec("").unwrap();
        assert_eq!(default.base_delay_ms, 60);
        assert_eq!(default.adaptive_factor, 2.0);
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
}
