//! Per-speaker jitter buffer: sequence/epoch handling, adaptive playout delay,
//! FEC/PLC concealment and resync. Pure logic: callers pass `now`/`arrival`
//! and own the [`VoiceDecoder`].

use crate::codec::{FRAME_SAMPLES, VoiceDecoder};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

pub const FRAME_MS: u32 = 20;
pub const DEFAULT_BASE_DELAY_MS: u32 = 60;
pub const DEFAULT_MIN_DELAY_MS: u32 = 60;
pub const DEFAULT_MAX_DELAY_MS: u32 = 200;
pub const DEFAULT_MAX_BUFFER_MS: u32 = 500;
pub const DEFAULT_MAX_CONCEAL: u32 = 5;
pub const DEFAULT_GAP_RESET_MS: u32 = 500;
/// Default multiplier on the EWMA arrival jitter in the target-delay formula.
pub const DEFAULT_ADAPTIVE_FACTOR: f64 = 2.0;
/// Default EWMA divisor: 1/16 is the RFC 3550 style smoothing factor
/// (~16 packets).
pub const DEFAULT_JITTER_SMOOTHING: f64 = 16.0;

/// Recent `arrival - seq * 20ms` samples used for the playout anchor.
const ANCHOR_WINDOW: usize = 100;
/// A timestamp jump larger than one second starts a new speech segment.
const TS_JUMP_SAMPLES: u32 = 48_000;

#[derive(Clone, Debug)]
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
        }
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
    pub plc_frames: u64,
    pub silence_ticks: u64,
    pub duplicates: u64,
    pub late: u64,
    pub overflow_dropped: u64,
    pub decode_errors: u64,
    pub resyncs: u64,
    pub new_segments: u64,
    pub epoch_switches: u64,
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
    /// Previous packet in arrival order: `(arrival, rel_seq)` for the EWMA.
    last_arrival: Option<(Instant, i64)>,
    /// Previous packet in arrival order: `(arrival, ts)` for gap detection.
    last_packet: Option<(Instant, u32)>,
    consecutive_missing: u32,
    started: bool,
    resync: bool,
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
            last_arrival: None,
            last_packet: None,
            consecutive_missing: 0,
            started: false,
            resync: false,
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

    /// Current playout target in milliseconds: clamp(base + 2J, min, max),
    /// rounded to whole 20 ms frames.
    pub fn target_delay_ms(&self) -> u32 {
        let raw = self.config.base_delay_ms as f64 + self.config.adaptive_factor * self.jitter_ms;
        let clamped = raw.clamp(
            self.config.min_delay_ms as f64,
            self.config.max_delay_ms as f64,
        );
        let rounded = (clamped / f64::from(FRAME_MS)).round() as u32 * FRAME_MS;
        rounded.clamp(self.config.min_delay_ms, self.config.max_delay_ms)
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

    pub fn push(&mut self, packet: JitterPacket, arrival: Instant) {
        self.stats.pushed += 1;

        let restart = match self.epoch {
            None => true,
            Some(epoch) if epoch != packet.epoch => {
                self.stats.epoch_switches += 1;
                true
            }
            Some(_) if self.resync => true,
            Some(_) => {
                if self.is_new_speech_segment(arrival, packet.ts) {
                    self.stats.new_segments += 1;
                    // The gap sample is not fed into the jitter EWMA and the
                    // old anchor window is discarded: a pause is not jitter.
                    true
                } else {
                    false
                }
            }
        };
        if restart {
            self.begin(packet.epoch, packet.seq, arrival);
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

        if let Some((prev_arrival, prev_rel)) = self.last_arrival {
            let delta_arrival_ms = arrival
                .saturating_duration_since(prev_arrival)
                .as_secs_f64()
                * 1000.0;
            let expected_ms = (rel - prev_rel) as f64 * f64::from(FRAME_MS);
            let deviation = (delta_arrival_ms - expected_ms).abs();
            self.jitter_ms += (deviation - self.jitter_ms) / self.config.jitter_smoothing.max(1.0);
        }
        self.last_arrival = Some((arrival, rel));
        if late {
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
        let max_frames = (self.config.max_buffer_ms / FRAME_MS).max(1) as usize;
        while self.packets.len() > max_frames {
            if let Some(oldest) = self.packets.keys().next().copied() {
                self.packets.remove(&oldest);
                self.stats.overflow_dropped += 1;
            }
        }
    }

    fn conceal(&mut self, decoder: &mut VoiceDecoder) -> JitterOutput {
        self.consecutive_missing += 1;
        if self.consecutive_missing > self.config.max_conceal {
            self.resync = true;
            self.stats.resyncs += 1;
            self.stats.silence_ticks += 1;
            return JitterOutput::Silence;
        }
        if let Some(next) = self
            .packets
            .get(&(self.next_rel + 1))
            .map(|p| p.opus.clone())
        {
            // Only count this as FEC recovery when the next packet actually
            // carries LBRR; otherwise decode_fec would just behave like PLC and
            // the report would show FEC counts for an encoder without FEC.
            if opus_codec::packet_has_lbrr(&next).unwrap_or(false)
                && let Ok(pcm) = decoder.decode_fec(&next)
            {
                self.stats.fec_recovered += 1;
                return JitterOutput::Concealed(pcm);
            }
        }
        match decoder.decode(None) {
            Ok(pcm) => {
                self.stats.plc_frames += 1;
                JitterOutput::Concealed(pcm)
            }
            Err(_) => {
                self.stats.decode_errors += 1;
                self.stats.silence_ticks += 1;
                JitterOutput::Silence
            }
        }
    }

    /// Advance by one 20 ms slot. Returns the next frame, a concealed frame
    /// (FEC or PLC), or Silence while waiting for the initial delay / resync.
    pub fn tick(&mut self, now: Instant, decoder: &mut VoiceDecoder) -> JitterOutput {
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

        let output = if let Some(packet) = self.packets.remove(&self.next_rel) {
            match decoder.decode(Some(&packet.opus)) {
                Ok(pcm) => {
                    self.stats.played += 1;
                    self.consecutive_missing = 0;
                    JitterOutput::Frame(pcm)
                }
                Err(_) => {
                    self.stats.decode_errors += 1;
                    self.conceal(decoder)
                }
            }
        } else {
            self.conceal(decoder)
        };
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
        let mut jitter = JitterBuffer::new();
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
        let mut jitter = JitterBuffer::new();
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
        assert_eq!(jitter.stats().plc_frames, 0);
    }

    #[test]
    fn double_loss_uses_plc_then_fec_from_the_next_packet() {
        let encoded = encode_fec(&speech_signal(12), 20);
        let base = Instant::now();
        let mut jitter = JitterBuffer::new();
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
    }

    #[test]
    fn ten_consecutive_losses_conceal_five_then_silence_and_resync() {
        let encoded = encode_fec(&speech_signal(18), 20);
        let base = Instant::now();
        let mut jitter = JitterBuffer::new();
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
        assert_eq!(jitter.stats().resyncs, 1);
        assert!(outputs.contains(&JitterOutput::Silence));
    }

    #[test]
    fn sequence_wraps_from_65535_to_zero() {
        let encoded = encode_plain(&sweep_signal(4));
        let expected = reference_decode(&encoded);
        let base = Instant::now();
        let mut jitter = JitterBuffer::new();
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
        let mut jitter = JitterBuffer::new();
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
        let mut jitter = JitterBuffer::new();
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
        let mut jitter = JitterBuffer::new();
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
        let mut jitter = JitterBuffer::new();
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
        let mut jitter = JitterBuffer::new();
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
            ..JitterConfig::default()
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
        let default = JitterBuffer::new();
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
        let mut jitter = JitterBuffer::new();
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
        let mut jitter = JitterBuffer::new();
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
        assert_eq!(config.max_delay_ms, 200);
        assert_eq!(config.max_buffer_ms, 500);
        assert_eq!(config.max_conceal, 5);
        assert_eq!(config.gap_reset_ms, 500);
        assert_eq!(config.adaptive_factor, 2.0);
        assert_eq!(config.jitter_smoothing, 16.0);
        assert_eq!(DEFAULT_ADAPTIVE_FACTOR, 2.0);
        assert_eq!(DEFAULT_JITTER_SMOOTHING, 16.0);
        let mut default = JitterBuffer::new();
        default.jitter_ms = 40.0;
        assert_eq!(default.target_delay_ms(), 140, "60 + 2 * 40");
        // The window/segment limits are unchanged.
        assert_eq!(DEFAULT_BASE_DELAY_MS, 60);
        assert_eq!(DEFAULT_MIN_DELAY_MS, 60);
        assert_eq!(DEFAULT_MAX_DELAY_MS, 200);
    }

    #[test]
    fn adaptive_factor_scales_the_jitter_term_of_the_target() {
        let target = |factor: f64| {
            let mut jitter = JitterBuffer::with_config(JitterConfig {
                adaptive_factor: factor,
                ..JitterConfig::default()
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
            ..JitterConfig::default()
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
                ..JitterConfig::default()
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
}
