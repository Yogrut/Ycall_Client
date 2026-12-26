//! P0 offline FEC bench (no WAV/trace files; deterministic in-memory speech-like signal).
//!
//! Run with:
//!   cargo test -p ycall-voice --test fec_offline --offline -- --nocapture --test-threads=1
//!
//! It compares FEC off/on and packet_loss_perc hints under controlled random loss,
//! checks the no-loss N6/catch-up invariants, and records the current N6 behavior
//! for 100 ms burst loss.

use std::time::{Duration, Instant};
use ycall_voice::{
    FRAME_SAMPLES, JitterBuffer, JitterOutput, JitterPacket, JitterStats, VoiceDecoder,
    VoiceEncoder,
};

const FRAMES: usize = 400; // 8 s of 20 ms frames
const FRAME_MS: u64 = 20;
const SEED_COUNT: usize = 3;
const ACTIVE_RMS: f64 = 200.0;
const SNR_CAP_DB: f64 = 40.0;
const FEC_HINTS: [i32; 5] = [5, 10, 15, 20, 30];
const LOSS_RATES: [u8; 3] = [5, 10, 15];

#[derive(Clone, Copy, Debug)]
struct EncoderSpec {
    bitrate: i32,
    fec: bool,
    hint: i32,
}

impl EncoderSpec {
    fn label(self) -> String {
        if self.fec {
            format!("FEC on 32k hint{}", self.hint)
        } else {
            format!("FEC off {}k", self.bitrate / 1000)
        }
    }
}

struct ConfigData {
    packets: Vec<Vec<u8>>,
    reference: Vec<[i16; FRAME_SAMPLES]>,
    payload_kbps: f64,
    lbrr_pct: f64,
    max_packet: usize,
    delay: isize,
    clean_seg_snr: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameKind {
    Normal,
    Fec,
    Plc,
}

struct FrameRecord {
    kind: FrameKind,
    pcm: [i16; FRAME_SAMPLES],
}

struct Run {
    frames: Vec<FrameRecord>,
    stats: JitterStats,
    targets: Vec<u32>,
}

fn speech_signal(frames: usize) -> Vec<i16> {
    let mut out = Vec::with_capacity(frames * FRAME_SAMPLES);
    let mut phase = 0.0f64;
    for n in 0..frames * FRAME_SAMPLES {
        let t = n as f64 / 48_000.0;
        let f0 = 165.0 + 25.0 * (2.0 * std::f64::consts::PI * 0.7 * t).sin();
        phase += 2.0 * std::f64::consts::PI * f0 / 48_000.0;
        let mut s = 0.0;
        for h in 1..=6 {
            s += (phase * h as f64).sin() / (h as f64).powf(1.25);
        }
        let env = if t.rem_euclid(0.30) < 0.24 {
            (std::f64::consts::PI * (t.rem_euclid(0.30) / 0.24))
                .sin()
                .powi(2)
        } else {
            0.0
        };
        out.push((9_000.0 * s * env / 2.2).round() as i16);
    }
    out
}

/// Pure 210 Hz tone with a syllable envelope: a tonal stress signal, NOT the
/// speech-like acceptance signal. It exposes Opus mode shifts when FEC forces
/// SILK/LBRR on non-speech content.
fn tonal_stress_signal(frames: usize) -> Vec<i16> {
    (0..frames * FRAME_SAMPLES)
        .map(|i| {
            let t = i as f64 / 48_000.0;
            let sample = 13_000.0 * (2.0 * std::f64::consts::PI * 210.0 * t).sin();
            let envelope = if t.rem_euclid(0.25) < 0.20 { 1.0 } else { 0.05 };
            (sample * envelope).round() as i16
        })
        .collect()
}

fn encode(signal: &[i16], spec: EncoderSpec) -> Vec<Vec<u8>> {
    let mut encoder = VoiceEncoder::new().unwrap();
    encoder.set_bitrate(spec.bitrate).unwrap();
    encoder.set_inband_fec(spec.fec).unwrap();
    encoder
        .set_packet_loss_perc(if spec.fec { spec.hint } else { 0 })
        .unwrap();
    encoder.set_dtx(false).unwrap();
    // Signal stays Auto (VoiceEncoder default); this is what production P1 uses.
    signal
        .chunks_exact(FRAME_SAMPLES)
        .map(|chunk| encoder.encode(chunk.try_into().unwrap()).unwrap())
        .collect()
}

fn decode_reference(packets: &[Vec<u8>]) -> Vec<[i16; FRAME_SAMPLES]> {
    let mut decoder = VoiceDecoder::new().unwrap();
    packets
        .iter()
        .map(|packet| decoder.decode(Some(packet)).unwrap())
        .collect()
}

fn make_config(spec: EncoderSpec, signal: &[i16]) -> ConfigData {
    let packets = encode(signal, spec);
    let reference = decode_reference(&packets);
    let payload_bits: usize = packets.iter().map(|p| p.len() * 8).sum();
    let seconds = FRAMES as f64 * FRAME_MS as f64 / 1000.0;
    let payload_kbps = payload_bits as f64 / seconds / 1000.0;
    let lbrr = packets
        .iter()
        .filter(|p| opus_codec::packet_has_lbrr(p).unwrap_or(false))
        .count();
    let lbrr_pct = 100.0 * lbrr as f64 / packets.len() as f64;
    let max_packet = packets.iter().map(Vec::len).max().unwrap_or(0);
    let decoded: Vec<i16> = reference.iter().flatten().copied().collect();
    let delay = best_delay(signal, &decoded, 1200);
    let clean_seg_snr = no_loss_seg_snr(signal, &reference, delay);
    ConfigData {
        packets,
        reference,
        payload_kbps,
        lbrr_pct,
        max_packet,
        delay,
        clean_seg_snr,
    }
}

fn best_delay(source: &[i16], decoded: &[i16], max_delay: isize) -> isize {
    // The first 120 frames are plenty to find the fixed codec delay; use a
    // step-2 coarse scan plus local refinement for speed in debug builds.
    let limit = source.len().min(decoded.len()).min(120 * FRAME_SAMPLES);
    let score = |delay: isize, step: usize| -> f64 {
        let start = if delay < 0 { (-delay) as usize } else { 0 };
        let end = (limit as isize).min(decoded.len() as isize - delay).max(0) as usize;
        if end <= start {
            return f64::MIN;
        }
        let mut sum = 0.0f64;
        let mut t = start;
        while t < end {
            sum += f64::from(source[t]) * f64::from(decoded[(t as isize + delay) as usize]);
            t += step;
        }
        sum
    };
    let mut best = (0isize, f64::MIN);
    for delay in (-max_delay..=max_delay).step_by(2) {
        let sum = score(delay, 2);
        if sum > best.1 {
            best = (delay, sum);
        }
    }
    let coarse = best.0;
    for delay in (coarse - 6)..=(coarse + 6) {
        if !(-max_delay..=max_delay).contains(&delay) {
            continue;
        }
        let sum = score(delay, 1);
        if sum > best.1 {
            best = (delay, sum);
        }
    }
    best.0
}

fn frame_rms(samples: &[i16]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples
        .iter()
        .map(|&sample| {
            let v = f64::from(sample);
            v * v
        })
        .sum();
    (sum / samples.len() as f64).sqrt()
}

fn frame_snr(reference: &[i16], probe: &[i16]) -> f64 {
    let mut signal = 0.0f64;
    let mut error = 0.0f64;
    for (&r, &p) in reference.iter().zip(probe.iter()) {
        let r = f64::from(r);
        let p = f64::from(p);
        signal += r * r;
        error += (r - p) * (r - p);
    }
    if signal <= 1e-9 {
        return SNR_CAP_DB;
    }
    10.0 * (signal / error.max(1e-12)).log10()
}

fn no_loss_seg_snr(source: &[i16], reference: &[[i16; FRAME_SAMPLES]], delay: isize) -> f64 {
    let mut sum = 0.0;
    let mut count = 0usize;
    for (k, frame) in reference.iter().enumerate() {
        let start = k as isize * FRAME_SAMPLES as isize - delay;
        if start < 0 || start as usize + FRAME_SAMPLES > source.len() {
            continue;
        }
        let window = &source[start as usize..start as usize + FRAME_SAMPLES];
        if frame_rms(window) < ACTIVE_RMS {
            continue;
        }
        sum += frame_snr(window, frame).min(SNR_CAP_DB);
        count += 1;
    }
    if count == 0 { 0.0 } else { sum / count as f64 }
}

fn simulate(config: &ConfigData, drop: &[bool]) -> Run {
    let mut jitter = JitterBuffer::new(); // N6 default + catch-up default on
    let mut decoder = VoiceDecoder::new().unwrap();
    let base = Instant::now();
    let events: Vec<(u64, JitterPacket)> = config
        .packets
        .iter()
        .enumerate()
        .filter(|(i, _)| !drop[*i])
        .map(|(i, packet)| {
            (
                i as u64 * FRAME_MS,
                JitterPacket {
                    seq: i as u16,
                    epoch: 0,
                    ts: i as u32 * 960,
                    opus: packet.clone(),
                },
            )
        })
        .collect();
    let mut next = 0usize;
    let mut t = 0u64;
    let until_ms = FRAMES as u64 * FRAME_MS + 900;
    let mut frames = Vec::new();
    let mut targets = Vec::new();
    while t <= until_ms {
        while next < events.len() && events[next].0 <= t {
            jitter.push(
                events[next].1.clone(),
                base + Duration::from_millis(events[next].0),
            );
            next += 1;
        }
        let before = jitter.stats().clone();
        let output = jitter.tick(base + Duration::from_millis(t), &mut decoder);
        let after = jitter.stats().clone();
        targets.push(jitter.target_delay_ms());
        match output {
            JitterOutput::Frame(pcm) => frames.push(FrameRecord {
                kind: FrameKind::Normal,
                pcm,
            }),
            JitterOutput::Concealed(pcm) => {
                let kind = if after.fec_recovered > before.fec_recovered {
                    FrameKind::Fec
                } else {
                    debug_assert!(after.plc_frames > before.plc_frames);
                    FrameKind::Plc
                };
                frames.push(FrameRecord { kind, pcm });
            }
            JitterOutput::Silence => {}
        }
        t += FRAME_MS;
    }
    Run {
        frames,
        stats: jitter.stats().clone(),
        targets,
    }
}

fn xorshift(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn random_mask(frames: usize, loss_rate: u8, mut seed: u64) -> Vec<bool> {
    (0..frames)
        .map(|_| (xorshift(&mut seed) % 100) < u64::from(loss_rate))
        .collect()
}

fn max_run(mask: &[bool]) -> usize {
    let mut run = 0usize;
    let mut max = 0usize;
    for &dropped in mask {
        if dropped {
            run += 1;
            max = max.max(run);
        } else {
            run = 0;
        }
    }
    max
}

/// Random masks for which N6 does not enter its new-speech-segment restart path
/// (max 3 consecutive losses). 4+ consecutive losses are covered separately by
/// the 100 ms burst section.
fn random_masks(loss_rate: u8) -> Vec<Vec<bool>> {
    let mut out = Vec::new();
    let mut seed = 0x9E37_79B9_7F4A_7C15u64 ^ (u64::from(loss_rate) << 32) ^ 0x51A3_2C6D;
    while out.len() < SEED_COUNT {
        seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mask = random_mask(FRAMES, loss_rate, seed);
        // Keep the first/last 10 frames so end_grace/N6 tail handling cannot
        // suppress a missing frame and break output-to-source mapping.
        for i in 0..10 {
            mask[i] = false;
            mask[FRAMES - 1 - i] = false;
        }
        // Avoid N6 double-loss restart and keep the test focused on FEC.
        if max_run(&mask) <= 3 {
            let dropped = mask.iter().filter(|x| **x).count();
            if dropped >= 8 {
                out.push(mask);
            }
        }
    }
    out
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

#[derive(Default, Clone, Debug)]
struct LossAggregate {
    dropped: f64,
    fec: f64,
    plc: f64,
    lost_active: f64,
    fec_snr: Vec<f64>,
    plc_snr: Vec<f64>,
    lost_snr: Vec<f64>,
    all_active_snr: Vec<f64>,
}

fn aggregate_loss(config: &ConfigData, masks: &[Vec<bool>]) -> (LossAggregate, Vec<Run>) {
    let mut agg = LossAggregate::default();
    let mut runs = Vec::new();
    for mask in masks {
        let run = simulate(config, mask);
        assert_eq!(
            run.frames.len(),
            FRAMES,
            "random masks with max run<=3 must not skip frames; stats={:?}",
            run.stats
        );
        assert_eq!(run.stats.warmup_skipped, 0, "unexpected seq-jump warmup");
        assert_eq!(run.stats.resyncs, 0, "unexpected resync");
        assert_eq!(run.stats.duplicates, 0);
        assert_eq!(run.stats.late, 0);
        assert_eq!(run.stats.overflow_dropped, 0);
        let mut active = vec![false; FRAMES];
        for (k, frame) in config.reference.iter().enumerate() {
            active[k] = frame_rms(frame) >= ACTIVE_RMS;
        }
        let mut dropped = 0usize;
        let mut fec = 0usize;
        let mut plc = 0usize;
        let mut lost_active = 0usize;
        for (k, record) in run.frames.iter().enumerate() {
            let snr = if active[k] {
                Some(frame_snr(&config.reference[k], &record.pcm).min(SNR_CAP_DB))
            } else {
                None
            };
            if let Some(snr) = snr {
                agg.all_active_snr.push(snr);
            }
            if *mask.get(k).unwrap_or(&false) {
                dropped += 1;
                match record.kind {
                    FrameKind::Fec => fec += 1,
                    FrameKind::Plc => plc += 1,
                    FrameKind::Normal => {}
                }
                if active[k] {
                    lost_active += 1;
                    let snr = snr.expect("active lost frame");
                    agg.lost_snr.push(snr);
                    match record.kind {
                        FrameKind::Fec => agg.fec_snr.push(snr),
                        FrameKind::Plc => agg.plc_snr.push(snr),
                        FrameKind::Normal => {}
                    }
                }
            }
        }
        assert_eq!(dropped, mask.iter().filter(|x| **x).count());
        assert_eq!(
            fec + plc,
            dropped,
            "every dropped non-skipped frame is FEC or PLC"
        );
        agg.dropped += dropped as f64;
        agg.fec += fec as f64;
        agg.plc += plc as f64;
        agg.lost_active += lost_active as f64;
        runs.push(run);
    }
    (agg, runs)
}

fn summarize(agg: &LossAggregate) -> (f64, f64, f64, f64, f64, f64) {
    let mean_lost = mean(&agg.lost_snr);
    let mean_fec = mean(&agg.fec_snr);
    let mean_plc = mean(&agg.plc_snr);
    let mean_all = mean(&agg.all_active_snr);
    (mean_lost, mean_fec, mean_plc, mean_all, agg.fec, agg.plc)
}

#[test]
fn p0_no_loss_acceptance() {
    let signal = speech_signal(FRAMES);
    let specs = [
        EncoderSpec {
            bitrate: 28_000,
            fec: false,
            hint: 0,
        },
        EncoderSpec {
            bitrate: 32_000,
            fec: false,
            hint: 0,
        },
        EncoderSpec {
            bitrate: 32_000,
            fec: true,
            hint: 10,
        },
        EncoderSpec {
            bitrate: 32_000,
            fec: true,
            hint: 20,
        },
        EncoderSpec {
            bitrate: 32_000,
            fec: true,
            hint: 30,
        },
    ];
    let no_drop = vec![false; FRAMES];
    let mut rows = Vec::new();
    let mut target_traces = Vec::new();
    let mut configs = Vec::new();
    for spec in specs {
        let config = make_config(spec, &signal);
        let run = simulate(&config, &no_drop);
        assert_eq!(run.frames.len(), FRAMES);
        assert_eq!(run.stats.late, 0);
        assert_eq!(run.stats.overflow_dropped, 0);
        assert_eq!(run.stats.resyncs, 0);
        assert_eq!(
            run.stats.fec_recovered, 0,
            "no loss => fec_recovered must be 0"
        );
        assert_eq!(run.stats.plc_frames, 0, "no loss => no PLC");
        let mut target_sorted = run.targets.clone();
        target_sorted.sort_unstable();
        let med = target_sorted[target_sorted.len() / 2];
        rows.push((
            spec.label(),
            run.targets.iter().min().copied().unwrap_or(0),
            med,
            run.targets.iter().max().copied().unwrap_or(0),
            run.stats.late,
            run.stats.overflow_dropped,
            run.stats.fec_recovered,
            config.clean_seg_snr,
            config.payload_kbps,
            config.lbrr_pct,
            config.delay,
            config.max_packet,
        ));
        target_traces.push(run.targets.clone());
        configs.push(config);
    }
    eprintln!("\n=== P0 no-loss (N6 default + catch-up on, 400 frames/8s, no VAD gating) ===");
    eprintln!(
        "config | target min/median/max | late | overflow | fec_rec | plc | segSNR_vs_source | kbps | LBRR% | delay_samples | max_pkt"
    );
    for (label, tmin, tmed, tmax, late, overflow, fec, seg, kbps, lbrr, delay, max_pkt) in &rows {
        eprintln!(
            "{label} | {tmin}/{tmed}/{tmax} | {late} | {overflow} | {fec} | 0 | {seg:.3} dB | {kbps:.2} | {lbrr:.1}% | {delay} | {max_pkt}"
        );
    }
    let off32 = &rows[1];
    assert_eq!(target_traces[0], target_traces[1]);
    for (index, (label, _hint)) in [("hint10", 10u8), ("hint20", 20), ("hint30", 30)]
        .into_iter()
        .enumerate()
    {
        let on32 = &rows[2 + index];
        let diff = on32.7 - off32.7;
        eprintln!(
            "ACCEPTANCE {label}: FEC on32(segSNR {:.3}) - FEC off32(segSNR {:.3}) = {diff:+.3} dB (limit |diff| <= 0.3 dB); FEC recovered={} (must be 0); payload={:.2} kbps; LBRR={:.1}%; max_pkt={}",
            on32.7, off32.7, on32.6, on32.8, on32.9, on32.11,
        );
        assert_eq!(target_traces[1], target_traces[2 + index]);
        assert!(
            diff.abs() <= 0.3,
            "{label}: no-loss segSNR difference too large: {diff:.3} dB"
        );
        assert!(
            on32.8 <= 40.0,
            "{label}: payload bitrate over 40 kbps cap: {:.2}",
            on32.8
        );
        assert_eq!(on32.6, 0, "{label}: fec_recovered must be 0 without loss");
    }
}

#[test]
fn p0_random_loss_hint_scan() {
    let signal = speech_signal(FRAMES);
    let masks: Vec<Vec<Vec<bool>>> = LOSS_RATES.iter().map(|rate| random_masks(*rate)).collect();

    eprintln!(
        "\n=== P0 random loss x packet_loss_perc hint (N6 default + catch-up on; 32 kbps; max independent run 3) ==="
    );
    eprintln!(
        "loss | hint(actual) | recovered/frame | PLC | recovery% | lost_segSNR | FEC_segSNR | PLC_segSNR | all_active_segSNR | payload_kbps | LBRR%"
    );
    for (rate_index, &rate) in LOSS_RATES.iter().enumerate() {
        let rate_masks = &masks[rate_index];
        let actual_loss = mean(
            &rate_masks
                .iter()
                .map(|mask| mask.iter().filter(|x| **x).count() as f64 / FRAMES as f64 * 100.0)
                .collect::<Vec<_>>(),
        );
        eprintln!(
            "--- loss {}% (actual mean {:.2}%, 3 seeds, masks max-run<=3) ---",
            rate, actual_loss
        );
        let off = make_config(
            EncoderSpec {
                bitrate: 32_000,
                fec: false,
                hint: 0,
            },
            &signal,
        );
        let (off_agg, _) = aggregate_loss(&off, rate_masks);
        let (off_lost, _, off_plc, off_all, _, _) = summarize(&off_agg);
        eprintln!(
            "{rate}% | FEC off32 | 0 | {:.1} | 0.0% | {:.2} dB | — | {:.2} dB | {:.2} dB | {:.2} | 0.0%",
            off_agg.plc / SEED_COUNT as f64,
            off_lost,
            off_plc,
            off_all,
            off.payload_kbps
        );
        let mut rows = Vec::new();
        for hint in FEC_HINTS {
            let config = make_config(
                EncoderSpec {
                    bitrate: 32_000,
                    fec: true,
                    hint,
                },
                &signal,
            );
            let (agg, _) = aggregate_loss(&config, rate_masks);
            let (lost, fec_snr, plc_snr, all, fec, plc) = summarize(&agg);
            let dropped = agg.dropped;
            let recovery = if dropped > 0.0 {
                100.0 * fec / dropped
            } else {
                0.0
            };
            eprintln!(
                "{rate}% | {hint} | {:.1} | {:.1} | {:.1}% | {:.2} dB | {} | {} | {:.2} dB | {:.2} | {:.1}%",
                fec / SEED_COUNT as f64,
                plc / SEED_COUNT as f64,
                recovery,
                lost,
                if fec_snr == 0.0 {
                    "—".to_owned()
                } else {
                    format!("{fec_snr:.2} dB")
                },
                if plc_snr == 0.0 {
                    "—".to_owned()
                } else {
                    format!("{plc_snr:.2} dB")
                },
                all,
                config.payload_kbps,
                config.lbrr_pct,
            );
            rows.push((
                hint,
                lost,
                fec / SEED_COUNT as f64,
                plc / SEED_COUNT as f64,
                config.payload_kbps,
                config.lbrr_pct,
            ));
        }
        // matched hint vs fixed 10 (same rate)
        let fixed = rows.iter().find(|r| r.0 == 10).unwrap();
        let matched_hint = match rate {
            5 => 5,
            10 => 10,
            15 => 15,
            _ => 10,
        };
        let matched = rows.iter().find(|r| r.0 == matched_hint).unwrap();
        eprintln!(
            "GAP loss {rate}%: matched hint {matched_hint} vs fixed 10: segSNR {:.2} vs {:.2} ({:+.2} dB); recovered {:.1} vs {:.1} ({:+.1}); payload kbps {:.2} vs {:.2} ({:+.2}); LBRR {:.1}% vs {:.1}%",
            matched.1,
            fixed.1,
            matched.1 - fixed.1,
            matched.2,
            fixed.2,
            matched.2 - fixed.2,
            matched.4,
            fixed.4,
            matched.4 - fixed.4,
            matched.5,
            fixed.5,
        );
        // Core invariants for FEC on under these random masks.
        let hint10 = rows.iter().find(|r| r.0 == 10).unwrap();
        assert!(hint10.2 > 0.0, "FEC recovered must be >0 at {rate}% loss");
        assert!(
            hint10.2 >= 1.0,
            "expected multiple FEC recoveries at {rate}% loss: {hint10:?}"
        );
        for row in &rows {
            assert!(row.4 <= 40.0, "payload kbps over 40 kbps: {row:?}");
        }
    }
}

#[test]
fn p0_burst_and_burst_limits() {
    let signal = speech_signal(FRAMES);
    let hints = [10, 20, 30];
    eprintln!("\n=== P0 100 ms burst (5 consecutive frames) under default N6 + catch-up ===");
    eprintln!(
        "config | burst start | played / 400 | FEC | PLC | warmup_skipped | resync | new_segments | skipped_frames"
    );
    for hint in hints {
        let config = make_config(
            EncoderSpec {
                bitrate: 32_000,
                fec: true,
                hint,
            },
            &signal,
        );
        for start in [20usize, 100, 200, 300] {
            let mut drop = vec![false; FRAMES];
            for dropped in drop.iter_mut().take(start + 5).skip(start) {
                *dropped = true;
            }
            let run = simulate(&config, &drop);
            let skipped = FRAMES - run.frames.len();
            eprintln!(
                "FEC on32 hint{hint} | {start} | {}/{} | {} | {} | {} | {} | {} | {}",
                run.frames.len(),
                FRAMES,
                run.stats.fec_recovered,
                run.stats.plc_frames,
                run.stats.warmup_skipped,
                run.stats.resyncs,
                run.stats.new_segments,
                skipped
            );
            // This is the current-N6 observation recorded by P0.
            assert_eq!(run.frames.len(), FRAMES - 5);
            assert_eq!(run.stats.fec_recovered, 0);
            assert_eq!(run.stats.plc_frames, 0);
            assert_eq!(run.stats.warmup_skipped, 4);
        }
    }
    eprintln!("\n--- burst-size curve under default N6 (FEC on32 hint20, start=20) ---");
    let config = make_config(
        EncoderSpec {
            bitrate: 32_000,
            fec: true,
            hint: 20,
        },
        &signal,
    );
    for size in 1..=8usize {
        let mut drop = vec![false; FRAMES];
        for dropped in drop.iter_mut().take(20 + size).skip(20) {
            *dropped = true;
        }
        let run = simulate(&config, &drop);
        eprintln!(
            "size={size} frames ({} ms): played={}/{} fec={} plc={} mid={} warmup_skipped={} resync={}",
            size * 20,
            run.frames.len(),
            FRAMES,
            run.stats.fec_recovered,
            run.stats.plc_frames,
            run.stats.plc_mid_frames,
            run.stats.warmup_skipped,
            run.stats.resyncs,
        );
    }
    eprintln!(
        "\n--- diagnostic only (NON-DEFAULT): warmup_jump_frames=8 lets a 5-frame burst be concealed/FEC ---"
    );
    let mut drop = vec![false; FRAMES];
    for dropped in drop.iter_mut().take(25).skip(20) {
        *dropped = true;
    }
    for hint in [10, 20, 30] {
        let config = make_config(
            EncoderSpec {
                bitrate: 32_000,
                fec: true,
                hint,
            },
            &signal,
        );
        // Re-run the same deterministic jitter setup with a non-default
        // warmup_jump_frames so the 5-frame seq gap is treated as loss.
        let mut jitter = JitterBuffer::with_config(ycall_voice::JitterConfig {
            warmup_jump_frames: 8,
            ..ycall_voice::JitterConfig::default()
        });
        let mut decoder = VoiceDecoder::new().unwrap();
        let base = Instant::now();
        let events: Vec<(u64, JitterPacket)> = config
            .packets
            .iter()
            .enumerate()
            .filter(|(i, _)| !drop[*i])
            .map(|(i, packet)| {
                (
                    i as u64 * FRAME_MS,
                    JitterPacket {
                        seq: i as u16,
                        epoch: 0,
                        ts: i as u32 * 960,
                        opus: packet.clone(),
                    },
                )
            })
            .collect();
        let mut next = 0usize;
        let mut t = 0u64;
        while t <= FRAMES as u64 * FRAME_MS + 900 {
            while next < events.len() && events[next].0 <= t {
                jitter.push(
                    events[next].1.clone(),
                    base + Duration::from_millis(events[next].0),
                );
                next += 1;
            }
            let _ = jitter.tick(base + Duration::from_millis(t), &mut decoder);
            t += FRAME_MS;
        }
        eprintln!(
            "diagnostic jump8 hint{hint}: fec={} plc={} mid={} warmup_skipped={} resync={} (target={} ms)",
            jitter.stats().fec_recovered,
            jitter.stats().plc_frames,
            jitter.stats().plc_mid_frames,
            jitter.stats().warmup_skipped,
            jitter.stats().resyncs,
            jitter.target_delay_ms()
        );
    }
}

#[test]
fn p0_tonal_stress_diagnostic() {
    // Speech-like signals are the acceptance target for 7a. This diagnostic
    // records that forcing FEC/SILK can lower no-loss quality on a pure tone.
    let signal = tonal_stress_signal(160);
    eprintln!(
        "\n=== P0 tonal stress diagnostic (210 Hz pure tone + envelope, 160 frames; NOT the speech gate) ==="
    );
    let specs = [
        EncoderSpec {
            bitrate: 28_000,
            fec: false,
            hint: 0,
        },
        EncoderSpec {
            bitrate: 32_000,
            fec: false,
            hint: 0,
        },
        EncoderSpec {
            bitrate: 32_000,
            fec: true,
            hint: 10,
        },
    ];
    for spec in specs {
        let packets = encode(&signal, spec);
        let reference = decode_reference(&packets);
        let decoded: Vec<i16> = reference.iter().flatten().copied().collect();
        let delay = best_delay(&signal, &decoded, 1200);
        let mut best = (delay, f64::MIN);
        // For this tonal signal best_delay's coarse step can land on a pitch
        // neighbor; refine around it with all samples.
        for candidate in (delay - 20)..=(delay + 20) {
            let mut sig = 0.0;
            let mut err = 0.0;
            for (t, &sample) in signal.iter().enumerate() {
                let di = t as isize + candidate;
                if di < 0 || di as usize >= decoded.len() {
                    continue;
                }
                let s = f64::from(sample);
                let d = f64::from(decoded[di as usize]);
                sig += s * s;
                err += (s - d) * (s - d);
            }
            let snr = 10.0 * (sig / err.max(1e-9)).log10();
            if snr > best.1 {
                best = (candidate, snr);
            }
        }
        let layout_bits: usize = packets.iter().map(|p| p.len() * 8).sum();
        let kbps = layout_bits as f64 / (160.0 * 0.02) / 1000.0;
        let lbrr = packets
            .iter()
            .filter(|p| opus_codec::packet_has_lbrr(p).unwrap_or(false))
            .count();
        eprintln!(
            "{}: no_loss_snr={:.2} dB (delay {}), payload_kbps={:.2}, LBRR={}/160",
            spec.label(),
            best.1,
            best.0,
            kbps,
            lbrr
        );
    }
    eprintln!(
        "NOTE: pure tone can lose ~3 dB when FEC forces SILK; speech-like multi-harmonic gate above is the 7a acceptance target."
    );
}
