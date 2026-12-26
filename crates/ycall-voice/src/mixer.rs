//! Downlink mixer: one jitter buffer + decoder per speaker slot, i32 sum and
//! clamp to i16 (no AGC). Unknown slots are held for a few frames until the
//! control Snapshot maps them; silent speakers are reclaimed after a timeout.

use crate::codec::{FRAME_SAMPLES, VoiceDecoder};
use crate::jitter::{JitterBuffer, JitterConfig, JitterOutput, JitterPacket, JitterStats};
use crate::session::AudioFrame;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

pub const DEFAULT_SPEAKER_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_UNKNOWN_SLOT_FRAMES: usize = 8;

#[derive(Clone, Debug)]
pub struct MixerConfig {
    pub jitter: JitterConfig,
    /// A speaker with no packet for this long is reclaimed.
    pub speaker_timeout: Duration,
    /// Frames cached per unknown slot before the mapping arrives.
    pub unknown_slot_frames: usize,
}

impl Default for MixerConfig {
    fn default() -> Self {
        Self {
            jitter: JitterConfig::default(),
            speaker_timeout: DEFAULT_SPEAKER_TIMEOUT,
            unknown_slot_frames: DEFAULT_UNKNOWN_SLOT_FRAMES,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MixerStats {
    pub mixed_frames: u64,
    pub speakers_reclaimed: u64,
    pub decoder_rebuilds: u64,
    pub decoder_errors: u64,
    pub unknown_buffered: u64,
    pub unknown_dropped: u64,
    pub unknown_flushed: u64,
}

/// Sum of a speaker's jitter-buffer counters over the mixer's lifetime (the
/// per-speaker buffers are dropped on reclaim, so the mixer accumulates them).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MixerTotals {
    pub played: u64,
    pub fec_recovered: u64,
    pub fec_attempted: u64,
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
    pub plc_tail_frames: u64,
    pub plc_mid_frames: u64,
    pub warmup_skipped: u64,
    pub warmup_late: u64,
    pub warmup_delay_over_100ms: u64,
    pub warmup_flagged: u64,
    pub speech_ends: u64,
    pub end_grace_resumes: u64,
    pub catchup_activations: u64,
    pub catchup_dropped_frames: u64,
    pub catchup_emergency_events: u64,
    pub catchup_emergency_dropped_frames: u64,
}

impl MixerTotals {
    fn add(&mut self, stats: &JitterStats) {
        self.played += stats.played;
        self.fec_recovered += stats.fec_recovered;
        self.fec_attempted += stats.fec_attempted;
        self.fec_failed += stats.fec_failed;
        self.plc_frames += stats.plc_frames;
        self.silence_ticks += stats.silence_ticks;
        self.duplicates += stats.duplicates;
        self.late += stats.late;
        self.overflow_dropped += stats.overflow_dropped;
        self.decode_errors += stats.decode_errors;
        self.resyncs += stats.resyncs;
        self.new_segments += stats.new_segments;
        self.epoch_switches += stats.epoch_switches;
        self.plc_tail_frames += stats.plc_tail_frames;
        self.plc_mid_frames += stats.plc_mid_frames;
        self.warmup_skipped += stats.warmup_skipped;
        self.warmup_late += stats.warmup_late;
        self.warmup_delay_over_100ms += stats.warmup_delay_over_100ms;
        self.warmup_flagged += stats.warmup_flagged;
        self.speech_ends += stats.speech_ends;
        self.end_grace_resumes += stats.end_grace_resumes;
        self.catchup_activations += stats.catchup_activations;
        self.catchup_dropped_frames += stats.catchup_dropped_frames;
        self.catchup_emergency_events += stats.catchup_emergency_events;
        self.catchup_emergency_dropped_frames += stats.catchup_emergency_dropped_frames;
    }
}

struct Speaker {
    decoder: VoiceDecoder,
    jitter: JitterBuffer,
    epoch: Option<u16>,
    last_packet_at: Instant,
}

pub struct Mixer {
    config: MixerConfig,
    speakers: HashMap<u8, Speaker>,
    known_slots: HashSet<u8>,
    pending_unknown: HashMap<u8, VecDeque<(JitterPacket, Instant)>>,
    stats: MixerStats,
    /// Accumulated jitter counters, including speakers already reclaimed.
    retired_totals: MixerTotals,
}

impl Mixer {
    pub fn new() -> Self {
        Self::with_config(MixerConfig::default())
    }

    pub fn with_config(config: MixerConfig) -> Self {
        Self {
            config,
            speakers: HashMap::new(),
            known_slots: HashSet::new(),
            pending_unknown: HashMap::new(),
            stats: MixerStats::default(),
            retired_totals: MixerTotals::default(),
        }
    }

    pub fn stats(&self) -> &MixerStats {
        &self.stats
    }

    pub fn speaker_count(&self) -> usize {
        self.speakers.len()
    }

    pub fn is_known_slot(&self, slot: u8) -> bool {
        self.known_slots.contains(&slot)
    }

    pub fn pending_unknown_len(&self, slot: u8) -> usize {
        self.pending_unknown.get(&slot).map_or(0, VecDeque::len)
    }

    /// Total number of buffered (not yet played) jitter-buffer packets across
    /// all live speakers. Used by VoiceCall's stats.
    pub fn jitter_buffered_packets(&self) -> usize {
        self.speakers
            .values()
            .map(|speaker| speaker.jitter.buffered_packets())
            .sum()
    }

    /// Largest buffered-packet count of any single live speaker. The jitter
    /// high-water event uses this per-speaker value (falling back to the sum
    /// only if a backend has no per-speaker data).
    pub fn max_speaker_buffered_packets(&self) -> usize {
        self.speakers
            .values()
            .map(|speaker| speaker.jitter.buffered_packets())
            .max()
            .unwrap_or(0)
    }

    /// Highest current adaptive playout target across live speakers, in ms
    /// (`None` when there is no speaker).
    pub fn max_target_delay_ms(&self) -> Option<u32> {
        self.speakers
            .values()
            .map(|speaker| speaker.jitter.target_delay_ms())
            .max()
    }

    /// Jitter counters across live and already-reclaimed speakers.
    pub fn totals(&self) -> MixerTotals {
        let mut totals = self.retired_totals.clone();
        for speaker in self.speakers.values() {
            totals.add(speaker.jitter.stats());
        }
        totals
    }

    /// Replace the set of known speaker slots (from `Snapshot.members`).
    /// Newly known slots get their pending first frames delivered.
    pub fn set_slots(&mut self, slots: &[u8]) {
        let next: HashSet<u8> = slots.iter().copied().collect();
        let added: Vec<u8> = next
            .iter()
            .filter(|slot| !self.known_slots.contains(slot))
            .copied()
            .collect();
        self.known_slots = next;
        for slot in added {
            if let Some(queue) = self.pending_unknown.remove(&slot) {
                for (packet, arrival) in queue {
                    self.stats.unknown_flushed += 1;
                    self.deliver(slot, packet, arrival);
                }
            }
        }
    }

    /// Feed one received downlink frame. Unknown slots are cached for a few
    /// frames until `set_slots` learns about them.
    pub fn push(&mut self, frame: AudioFrame, arrival: Instant) {
        let packet = JitterPacket {
            seq: frame.seq,
            epoch: frame.epoch,
            ts: frame.ts,
            opus: frame.bytes,
        };
        if !self.known_slots.contains(&frame.slot) {
            let cap = self.config.unknown_slot_frames.max(1);
            let queue = self.pending_unknown.entry(frame.slot).or_default();
            if queue.len() >= cap {
                queue.pop_front();
                self.stats.unknown_dropped += 1;
            }
            queue.push_back((packet, arrival));
            self.stats.unknown_buffered += 1;
            return;
        }
        self.deliver(frame.slot, packet, arrival);
    }

    fn deliver(&mut self, slot: u8, packet: JitterPacket, arrival: Instant) {
        if !self.speakers.contains_key(&slot) {
            match VoiceDecoder::new() {
                Ok(decoder) => {
                    self.speakers.insert(
                        slot,
                        Speaker {
                            decoder,
                            jitter: JitterBuffer::with_config(self.config.jitter.clone()),
                            epoch: None,
                            last_packet_at: arrival,
                        },
                    );
                }
                Err(_) => {
                    self.stats.decoder_errors += 1;
                    return;
                }
            }
        }
        let speaker = self
            .speakers
            .get_mut(&slot)
            .expect("speaker inserted above");
        if speaker.epoch != Some(packet.epoch) {
            if speaker.epoch.is_some() {
                // A slot may be reused by another speaker after an epoch change;
                // a fresh decoder avoids carrying the old speaker's state.
                match VoiceDecoder::new() {
                    Ok(decoder) => {
                        speaker.decoder = decoder;
                        self.stats.decoder_rebuilds += 1;
                    }
                    Err(_) => self.stats.decoder_errors += 1,
                }
            }
            speaker.epoch = Some(packet.epoch);
        }
        speaker.last_packet_at = arrival;
        speaker.jitter.push(packet, arrival);
    }

    /// Produce one 20 ms mixed frame: i32 accumulate, clamp to i16, no AGC.
    pub fn tick(&mut self, now: Instant) -> [i16; FRAME_SAMPLES] {
        if !self.speakers.is_empty() {
            let timeout = self.config.speaker_timeout;
            let retired = &mut self.retired_totals;
            let mut reclaimed = 0u64;
            self.speakers.retain(|_, speaker| {
                let idle = now.saturating_duration_since(speaker.last_packet_at);
                if idle > timeout {
                    retired.add(speaker.jitter.stats());
                    reclaimed += 1;
                    false
                } else {
                    true
                }
            });
            self.stats.speakers_reclaimed += reclaimed;
        }

        let mut accumulator = [0i32; FRAME_SAMPLES];
        for speaker in self.speakers.values_mut() {
            let Speaker {
                decoder,
                jitter,
                epoch: _,
                last_packet_at: _,
            } = speaker;
            match jitter.tick(now, decoder) {
                JitterOutput::Frame(pcm) | JitterOutput::Concealed(pcm) => {
                    for (sum, sample) in accumulator.iter_mut().zip(pcm) {
                        *sum += i32::from(sample);
                    }
                }
                JitterOutput::Silence => {}
            }
        }
        self.stats.mixed_frames += 1;
        clamp_mix(&accumulator)
    }
}

impl Default for Mixer {
    fn default() -> Self {
        Self::new()
    }
}

fn clamp_mix(accumulator: &[i32; FRAME_SAMPLES]) -> [i16; FRAME_SAMPLES] {
    let mut out = [0i16; FRAME_SAMPLES];
    for (slot, &sum) in out.iter_mut().zip(accumulator) {
        *slot = sum.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    }
    out
}

/// Mix already decoded frames: i32 sum, clamp to i16 (no AGC).
pub fn mix_frames(frames: &[[i16; FRAME_SAMPLES]]) -> [i16; FRAME_SAMPLES] {
    let mut accumulator = [0i32; FRAME_SAMPLES];
    for frame in frames {
        for (sum, sample) in accumulator.iter_mut().zip(frame) {
            *sum += i32::from(*sample);
        }
    }
    clamp_mix(&accumulator)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::VoiceEncoder;

    fn sine_stream(frames: usize, hz: f64, amplitude: f64) -> Vec<i16> {
        (0..frames * FRAME_SAMPLES)
            .map(|i| {
                let t = i as f64 / 48_000.0;
                (amplitude * (2.0 * std::f64::consts::PI * hz * t).sin()).round() as i16
            })
            .collect()
    }

    fn encode(signal: &[i16]) -> Vec<Vec<u8>> {
        let mut encoder = VoiceEncoder::new().unwrap();
        signal
            .chunks_exact(FRAME_SAMPLES)
            .map(|chunk| encoder.encode(chunk.try_into().unwrap()).unwrap())
            .collect()
    }

    fn frame(slot: u8, seq: u16, epoch: u16, bytes: &[u8]) -> AudioFrame {
        AudioFrame {
            slot,
            priority: false,
            epoch,
            seq,
            ts: u32::from(seq) * 960,
            bytes: bytes.to_vec(),
        }
    }

    fn reference(packets: &[Vec<u8>]) -> Vec<[i16; FRAME_SAMPLES]> {
        let mut decoder = VoiceDecoder::new().unwrap();
        packets
            .iter()
            .map(|packet| decoder.decode(Some(packet)).unwrap())
            .collect()
    }

    #[test]
    fn mix_frames_sums_in_i32_and_clamps_to_i16() {
        assert_eq!(
            mix_frames(&[[20_000i16; FRAME_SAMPLES], [20_000i16; FRAME_SAMPLES]]),
            [i16::MAX; FRAME_SAMPLES]
        );
        assert_eq!(
            mix_frames(&[[-20_000i16; FRAME_SAMPLES], [-20_000i16; FRAME_SAMPLES]]),
            [i16::MIN; FRAME_SAMPLES]
        );
        assert_eq!(
            mix_frames(&[[100i16; FRAME_SAMPLES], [-100i16; FRAME_SAMPLES]]),
            [0i16; FRAME_SAMPLES]
        );
        assert_eq!(
            mix_frames(&[[1234i16; FRAME_SAMPLES]]),
            [1234i16; FRAME_SAMPLES]
        );
        assert_eq!(mix_frames(&[]), [0i16; FRAME_SAMPLES]);
    }

    #[test]
    fn two_speakers_are_mixed_sample_by_sample() {
        let frames = 30;
        let packets_1 = encode(&sine_stream(frames, 300.0, 8_000.0));
        let packets_2 = encode(&sine_stream(frames, 450.0, 6_000.0));
        let pcm_1 = reference(&packets_1);
        let pcm_2 = reference(&packets_2);
        let expected: Vec<[i16; FRAME_SAMPLES]> = (0..frames)
            .map(|i| mix_frames(&[pcm_1[i], pcm_2[i]]))
            .collect();

        let base = Instant::now();
        let mut mixer = Mixer::new();
        mixer.set_slots(&[1, 2]);
        let mut outputs = Vec::new();
        for tick_index in 0..=((frames - 1) as u64 + 3) {
            let at = tick_index * 20;
            if (tick_index as usize) < frames {
                let index = tick_index as usize;
                mixer.push(
                    frame(1, index as u16, 0, &packets_1[index]),
                    base + Duration::from_millis(at),
                );
                mixer.push(
                    frame(2, index as u16, 0, &packets_2[index]),
                    base + Duration::from_millis(at),
                );
            }
            outputs.push(mixer.tick(base + Duration::from_millis(at)));
        }
        // 60 ms target delay = 3 frames of leading silence.
        assert_eq!(&outputs[..3], &[[0i16; FRAME_SAMPLES]; 3]);
        assert_eq!(&outputs[3..3 + frames], expected.as_slice());
        let totals = mixer.totals();
        assert_eq!(totals.played, (frames * 2) as u64);
        assert_eq!(totals.plc_frames + totals.fec_recovered, 0);
        assert_eq!(mixer.speaker_count(), 2);
    }

    #[test]
    fn unknown_slot_frames_are_buffered_until_set_slots() {
        let frames = 5;
        let packets = encode(&sine_stream(frames, 440.0, 9_000.0));
        let expected = reference(&packets);
        let base = Instant::now();
        let mut mixer = Mixer::new();

        for (i, packet) in packets.iter().enumerate() {
            mixer.push(
                frame(7, i as u16, 0, packet),
                base + Duration::from_millis(i as u64 * 20),
            );
        }
        for i in 0..frames {
            assert_eq!(
                mixer.tick(base + Duration::from_millis(i as u64 * 20)),
                [0i16; FRAME_SAMPLES]
            );
        }
        assert_eq!(mixer.speaker_count(), 0);
        assert_eq!(mixer.pending_unknown_len(7), frames);
        assert_eq!(mixer.stats().unknown_buffered, frames as u64);

        mixer.set_slots(&[7]);
        assert_eq!(mixer.stats().unknown_flushed, frames as u64);
        assert_eq!(mixer.pending_unknown_len(7), 0);
        let mut decoded = Vec::new();
        for tick_index in 5..(5 + frames as u64) {
            let pcm = mixer.tick(base + Duration::from_millis(tick_index * 20));
            decoded.push(pcm);
        }
        assert_eq!(decoded, expected);
        assert_eq!(mixer.speaker_count(), 1);
    }

    #[test]
    fn a_silent_speaker_is_reclaimed_after_five_seconds_but_not_before() {
        let packets = encode(&sine_stream(1, 440.0, 9_000.0));
        let base = Instant::now();
        let mut mixer = Mixer::new();
        mixer.set_slots(&[1]);
        mixer.push(frame(1, 0, 0, &packets[0]), base);
        mixer.tick(base + Duration::from_millis(60));
        assert_eq!(mixer.speaker_count(), 1);
        mixer.tick(base + Duration::from_secs(4));
        assert_eq!(mixer.speaker_count(), 1);
        mixer.tick(base + Duration::from_secs(6));
        assert_eq!(mixer.speaker_count(), 0);
        assert_eq!(mixer.stats().speakers_reclaimed, 1);
        assert_eq!(
            mixer.tick(base + Duration::from_secs(6)),
            [0i16; FRAME_SAMPLES]
        );
    }

    #[test]
    fn epoch_change_rebuilds_the_speakers_decoder() {
        let packets_a = encode(&sine_stream(2, 300.0, 10_000.0));
        let packets_b = encode(&sine_stream(2, 700.0, 10_000.0));
        let expected_b0 = VoiceDecoder::new()
            .unwrap()
            .decode(Some(&packets_b[0]))
            .unwrap();
        let base = Instant::now();
        let mut mixer = Mixer::new();
        mixer.set_slots(&[3]);
        mixer.push(frame(3, 0, 0, &packets_a[0]), base);
        mixer.push(
            frame(3, 1, 0, &packets_a[1]),
            base + Duration::from_millis(20),
        );
        mixer.tick(base + Duration::from_millis(60));
        mixer.tick(base + Duration::from_millis(80));
        assert_eq!(mixer.stats().decoder_rebuilds, 0);

        // Same slot, new epoch: the speaker changed, so the decoder is rebuilt.
        mixer.push(
            frame(3, 0, 1, &packets_b[0]),
            base + Duration::from_millis(200),
        );
        let mut first_b = None;
        for tick_index in 10..=13 {
            let pcm = mixer.tick(base + Duration::from_millis(tick_index * 20));
            if pcm.iter().any(|&sample| sample != 0) && first_b.is_none() {
                first_b = Some(pcm);
            }
        }
        assert_eq!(mixer.stats().decoder_rebuilds, 1);
        assert_eq!(first_b, Some(expected_b0));
    }
}
