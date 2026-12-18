//! Pure conversion logic: sample formats, channel down/up-mix, rubato-based
//! stream resampling and 20 ms frame assembly. No device access, so it is
//! unit tested on every platform.
//!
//! HARD RULE for the audio callbacks that call into this module: no heap
//! allocation, no locking, no decoding, no network. All buffers and resampler
//! instances are created in `new()` before the stream starts; `process`/`fill`
//! only touch those preallocated buffers and atomic-free state.

use crate::filter::HighpassFilter;
use crate::ring::PlaybackRing;
use crate::{FRAME_SAMPLES, TARGET_RATE};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Indexing, Resampler};

/// Fixed input chunk handed to rubato (frames per channel at the input rate).
/// 480 frames is 10 ms at 48 kHz; it is deliberately small to keep the FFT
/// block (and its half-block delay) small in the audio callback.
pub const RESAMPLE_CHUNK_FRAMES: usize = 480;

/// Convert a native sample to normalised f32 in [-1, 1].
pub trait SampleToF32: Copy {
    fn to_f32(self) -> f32;
}

impl SampleToF32 for f32 {
    fn to_f32(self) -> f32 {
        self
    }
}
impl SampleToF32 for f64 {
    fn to_f32(self) -> f32 {
        self as f32
    }
}
impl SampleToF32 for i16 {
    fn to_f32(self) -> f32 {
        self as f32 / 32768.0
    }
}
impl SampleToF32 for i32 {
    fn to_f32(self) -> f32 {
        self as f32 / 2_147_483_648.0
    }
}
impl SampleToF32 for i8 {
    fn to_f32(self) -> f32 {
        self as f32 / 128.0
    }
}
impl SampleToF32 for u8 {
    fn to_f32(self) -> f32 {
        (self as f32 - 128.0) / 128.0
    }
}
impl SampleToF32 for u16 {
    fn to_f32(self) -> f32 {
        (self as f32 - 32768.0) / 32768.0
    }
}
impl SampleToF32 for u32 {
    fn to_f32(self) -> f32 {
        (self as f64 - 2_147_483_648.0) as f32 / 2_147_483_648.0
    }
}

/// Convert normalised f32 to a device sample, clamping to the valid range.
pub trait F32ToSample: Copy {
    fn from_f32(value: f32) -> Self;
}

impl F32ToSample for f32 {
    fn from_f32(value: f32) -> Self {
        value.clamp(-1.0, 1.0)
    }
}
impl F32ToSample for f64 {
    fn from_f32(value: f32) -> Self {
        f64::from(value.clamp(-1.0, 1.0))
    }
}
impl F32ToSample for i16 {
    fn from_f32(value: f32) -> Self {
        (value.clamp(-1.0, 1.0) * 32767.0).round() as i16
    }
}
impl F32ToSample for i32 {
    fn from_f32(value: f32) -> Self {
        (f64::from(value.clamp(-1.0, 1.0)) * 2_147_483_647.0).round() as i32
    }
}
impl F32ToSample for i8 {
    fn from_f32(value: f32) -> Self {
        (value.clamp(-1.0, 1.0) * 127.0).round() as i8
    }
}
impl F32ToSample for u8 {
    fn from_f32(value: f32) -> Self {
        (value.clamp(-1.0, 1.0) * 127.0 + 128.0).round() as u8
    }
}
impl F32ToSample for u16 {
    fn from_f32(value: f32) -> Self {
        (value.clamp(-1.0, 1.0) * 32767.0 + 32768.0).round() as u16
    }
}
impl F32ToSample for u32 {
    fn from_f32(value: f32) -> Self {
        (f64::from(value.clamp(-1.0, 1.0)) * 2_147_483_647.0 + 2_147_483_648.0).round() as u32
    }
}

pub fn i16_to_f32(sample: i16) -> f32 {
    sample as f32 / 32768.0
}

pub fn f32_to_i16(value: f32) -> i16 {
    i16::from_f32(value)
}

/// Down-mix interleaved frames to mono by averaging the channels.
pub fn downmix_to_mono<T: SampleToF32>(
    interleaved: &[T],
    channels: usize,
    out: &mut [f32],
) -> usize {
    if channels == 0 {
        return 0;
    }
    let frames = (interleaved.len() / channels).min(out.len());
    for (frame_index, out_slot) in out.iter_mut().take(frames).enumerate() {
        let base = frame_index * channels;
        let mut sum = 0.0f32;
        for channel in 0..channels {
            sum += interleaved[base + channel].to_f32();
        }
        *out_slot = sum / channels as f32;
    }
    frames
}

/// Up-mix mono to interleaved channels by duplicating each sample.
pub fn spread_mono(mono: &[f32], channels: usize, out: &mut [f32]) -> usize {
    if channels == 0 {
        return 0;
    }
    let frames = mono.len().min(out.len() / channels);
    for (frame_index, &sample) in mono.iter().take(frames).enumerate() {
        let base = frame_index * channels;
        for channel in 0..channels {
            out[base + channel] = sample;
        }
    }
    frames
}

/// A rubato Fft resampler for ONE mono channel, driven one input sample at a
/// time. All buffers are allocated in `new`; `push_sample` never allocates.
///
/// Input chunks are the "fixed" side (`FixedSync::Input`), so each chunk of
/// `RESAMPLE_CHUNK_FRAMES` input frames produces a variable number of output
/// frames, which are buffered until the caller drains them with
/// `take_output`/`pop_sample`.
pub struct MonoResampler {
    inner: Fft<f32>,
    chunk: usize,
    in_buf: Vec<f32>,
    in_len: usize,
    out_buf: Vec<f32>,
    out_start: usize,
    out_end: usize,
    delay_frames: usize,
}

impl MonoResampler {
    /// `input_rate` → `output_rate` (e.g. 44100 → 48000).
    pub fn new(input_rate: u32, output_rate: u32, chunk: usize) -> Result<Self, String> {
        let inner = Fft::<f32>::new(
            input_rate as usize,
            output_rate as usize,
            chunk,
            1,
            FixedSync::Input,
        )
        .map_err(|error| format!("无法创建重采样器：{error}"))?;
        let out_max = inner.output_frames_max();
        let delay_frames = inner.output_delay();
        Ok(Self {
            inner,
            chunk,
            in_buf: vec![0.0; chunk],
            in_len: 0,
            out_buf: vec![0.0; out_max],
            out_start: 0,
            out_end: 0,
            delay_frames,
        })
    }

    /// Resampler delay in output frames (for the echo latency report).
    pub fn output_delay_frames(&self) -> usize {
        self.delay_frames
    }

    pub fn chunk_frames(&self) -> usize {
        self.chunk
    }

    pub fn output_frames_max(&self) -> usize {
        self.out_buf.len()
    }

    /// Output frames produced and not yet consumed.
    pub fn available(&self) -> usize {
        self.out_end - self.out_start
    }

    /// Feed one input-rate mono sample. When a full chunk is buffered the FFT
    /// runs and its output becomes available through `pop_sample`/`take_output`.
    /// Returns true if a resample call was attempted (even if it failed).
    pub fn push_sample(&mut self, sample: f32) -> bool {
        self.in_buf[self.in_len] = sample;
        self.in_len += 1;
        if self.in_len == self.chunk {
            self.in_len = 0;
            self.run_chunk();
            return true;
        }
        false
    }

    fn run_chunk(&mut self) {
        let capacity = self.out_buf.len();
        let chunk = self.chunk;
        let input_adapter = InterleavedSlice::new(&self.in_buf, 1, chunk);
        let output_adapter = InterleavedSlice::new_mut(&mut self.out_buf, 1, capacity);
        let produced = match (input_adapter, output_adapter) {
            (Ok(input_adapter), Ok(mut output_adapter)) => {
                match self.inner.process_into_buffer(
                    &input_adapter,
                    &mut output_adapter,
                    Some(&Indexing::new()),
                ) {
                    Ok((_, written)) => written,
                    Err(_) => 0,
                }
            }
            _ => 0,
        };
        self.out_start = 0;
        self.out_end = produced;
    }

    pub fn pop_sample(&mut self) -> Option<f32> {
        if self.out_start < self.out_end {
            let sample = self.out_buf[self.out_start];
            self.out_start += 1;
            Some(sample)
        } else {
            None
        }
    }

    /// Copy up to `out.len()` pending output frames; returns the count.
    pub fn take_output(&mut self, out: &mut [f32]) -> usize {
        let count = self.available().min(out.len());
        out[..count].copy_from_slice(&self.out_buf[self.out_start..self.out_start + count]);
        self.out_start += count;
        count
    }
}

/// Capture callback pipeline: interleaved native samples → mono f32 →
/// (rubato resample when native rate != 48 kHz) → 80 Hz high-pass (DC block) →
/// 48 kHz i16 → 960-sample frames.
///
/// All buffers are allocated in `new`; `process` is allocation-free.
pub struct CapturePipeline {
    channels: usize,
    resampler: Option<MonoResampler>,
    highpass: Option<HighpassFilter>,
    frame: [i16; FRAME_SAMPLES],
    frame_len: usize,
}

impl CapturePipeline {
    pub fn new(sample_rate: u32, channels: u16) -> Result<Self, String> {
        Self::with_options(sample_rate, channels, true)
    }

    /// Like `new`, with an explicit switch for the 80 Hz DC-blocking high-pass
    /// (`echo --no-highpass` uses `false` for an A/B comparison). The filter
    /// state is created here, before the stream starts; `process` never
    /// allocates or locks.
    pub fn with_options(sample_rate: u32, channels: u16, highpass: bool) -> Result<Self, String> {
        let channels = channels.max(1) as usize;
        let resampler = if sample_rate == TARGET_RATE {
            None
        } else {
            Some(MonoResampler::new(
                sample_rate,
                TARGET_RATE,
                RESAMPLE_CHUNK_FRAMES,
            )?)
        };
        Ok(Self {
            channels,
            resampler,
            highpass: highpass.then(HighpassFilter::for_pipeline),
            frame: [0i16; FRAME_SAMPLES],
            frame_len: 0,
        })
    }

    pub fn is_resampling(&self) -> bool {
        self.resampler.is_some()
    }

    pub fn highpass_enabled(&self) -> bool {
        self.highpass.is_some()
    }

    /// Resampler delay in 48 kHz output frames (0 when not resampling).
    pub fn resampler_delay_frames(&self) -> usize {
        self.resampler
            .as_ref()
            .map_or(0, MonoResampler::output_delay_frames)
    }

    /// Feed one callback's interleaved input slice. Calls `emit` for every
    /// complete 960-sample 48 kHz frame.
    pub fn process<T: SampleToF32>(
        &mut self,
        interleaved: &[T],
        mut emit: impl FnMut([i16; FRAME_SAMPLES]),
    ) {
        let channels = self.channels;
        for frame_samples in interleaved.chunks_exact(channels) {
            let mut sum = 0.0f32;
            for &sample in frame_samples {
                sum += sample.to_f32();
            }
            let mono = sum / channels as f32;
            if let Some(resampler) = self.resampler.as_mut() {
                resampler.push_sample(mono);
                while let Some(sample) = resampler.pop_sample() {
                    let sample = match self.highpass.as_mut() {
                        Some(filter) => filter.process(sample),
                        None => sample,
                    };
                    push_frame_sample(
                        &mut self.frame,
                        &mut self.frame_len,
                        f32_to_i16(sample),
                        &mut emit,
                    );
                }
            } else {
                let sample = match self.highpass.as_mut() {
                    Some(filter) => filter.process(mono),
                    None => mono,
                };
                push_frame_sample(
                    &mut self.frame,
                    &mut self.frame_len,
                    f32_to_i16(sample),
                    &mut emit,
                );
            }
        }
    }
}

fn push_frame_sample(
    frame: &mut [i16; FRAME_SAMPLES],
    frame_len: &mut usize,
    sample: i16,
    emit: &mut impl FnMut([i16; FRAME_SAMPLES]),
) {
    frame[*frame_len] = sample;
    *frame_len += 1;
    if *frame_len == FRAME_SAMPLES {
        emit(*frame);
        *frame_len = 0;
    }
}

/// Playback callback pipeline: 48 kHz mono i16 ring → (rubato resample when the
/// output device rate != 48 kHz) → interleaved device format.
///
/// All buffers are allocated in `new`; `fill` is allocation-free and never
/// blocks. When the ring runs dry, missing samples are zeros and `fill`
/// returns `true` so the caller can count one underrun event.
pub struct PlaybackPipeline {
    channels: usize,
    resampler: Option<MonoResampler>,
    ready: Vec<f32>,
    ready_pos: usize,
    ready_len: usize,
    ring_chunk: Vec<i16>,
    delay_frames: usize,
}

impl PlaybackPipeline {
    pub fn new(sample_rate: u32, channels: u16) -> Result<Self, String> {
        let channels = channels.max(1) as usize;
        let resampler = if sample_rate == TARGET_RATE {
            None
        } else {
            Some(MonoResampler::new(
                TARGET_RATE,
                sample_rate,
                RESAMPLE_CHUNK_FRAMES,
            )?)
        };
        let ready_capacity = resampler
            .as_ref()
            .map_or(0, MonoResampler::output_frames_max);
        let ready = vec![0.0; ready_capacity];
        let delay_frames = resampler
            .as_ref()
            .map_or(0, MonoResampler::output_delay_frames);
        Ok(Self {
            channels,
            resampler,
            ready,
            ready_pos: 0,
            ready_len: 0,
            ring_chunk: vec![0i16; RESAMPLE_CHUNK_FRAMES],
            delay_frames,
        })
    }

    pub fn is_resampling(&self) -> bool {
        self.resampler.is_some()
    }

    /// Resampler delay in native output frames (0 when not resampling).
    pub fn resampler_delay_frames(&self) -> usize {
        self.delay_frames
    }

    /// Fill an interleaved output buffer. Returns true when the ring ran dry
    /// during this callback (one underrun event).
    pub fn fill<T: F32ToSample>(&mut self, out: &mut [T], ring: &PlaybackRing) -> bool {
        let channels = self.channels;
        let frames = out.len() / channels;
        let mut short = false;

        if self.resampler.is_none() {
            for frame_index in 0..frames {
                let sample = match ring.pop_sample() {
                    Some(sample) => i16_to_f32(sample),
                    None => {
                        short = true;
                        0.0
                    }
                };
                let base = frame_index * channels;
                for channel in 0..channels {
                    out[base + channel] = T::from_f32(sample);
                }
            }
            return short;
        }

        let mut produced = 0usize;
        let mut guard = 0usize;
        while produced < frames {
            if self.ready_pos >= self.ready_len {
                guard += 1;
                if guard > frames / self.ring_chunk.len() + 8 {
                    break;
                }
                for slot in &mut self.ring_chunk {
                    match ring.pop_sample() {
                        Some(sample) => *slot = sample,
                        None => {
                            short = true;
                            *slot = 0;
                        }
                    }
                }
                let Some(resampler) = self.resampler.as_mut() else {
                    break;
                };
                for &sample in &self.ring_chunk {
                    resampler.push_sample(i16_to_f32(sample));
                }
                let written = resampler.take_output(&mut self.ready);
                self.ready_pos = 0;
                self.ready_len = written;
                continue;
            }
            while produced < frames && self.ready_pos < self.ready_len {
                let sample = self.ready[self.ready_pos];
                self.ready_pos += 1;
                let base = produced * channels;
                for channel in 0..channels {
                    out[base + channel] = T::from_f32(sample);
                }
                produced += 1;
            }
        }

        if produced < frames {
            // Resampler could not produce enough (should not happen); stay silent.
            short = true;
            for slot in &mut out[produced * channels..] {
                *slot = T::from_f32(0.0);
            }
        }
        short
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_wave(samples: usize, rate: u32, hz: f32, amp: f32) -> Vec<f32> {
        (0..samples)
            .map(|i| {
                let t = i as f32 / rate as f32;
                amp * (2.0 * std::f32::consts::PI * hz * t).sin()
            })
            .collect()
    }

    fn zero_crossings(samples: &[f32]) -> usize {
        samples
            .windows(2)
            .filter(|pair| (pair[0] < 0.0) != (pair[1] < 0.0))
            .count()
    }

    /// Estimate the tone frequency from zero crossings in the stable tail
    /// (skips the resampler's startup transient / delay).
    fn tone_hz(samples: &[f32], rate: u32, skip: usize) -> f32 {
        let tail = &samples[skip.min(samples.len())..];
        if tail.len() < 2 {
            return 0.0;
        }
        zero_crossings(tail) as f32 * rate as f32 / (2.0 * tail.len() as f32)
    }

    fn frames_to_f32(frames: &[[i16; FRAME_SAMPLES]]) -> Vec<f32> {
        frames
            .iter()
            .flat_map(|frame| frame.iter().map(|&sample| i16_to_f32(sample)))
            .collect()
    }

    #[test]
    fn downmix_averages_channels_and_spread_duplicates_mono() {
        let interleaved = [1.0f32, -1.0, 0.5, 0.5, 0.2, 0.6];
        let mut mono = [0.0f32; 3];
        assert_eq!(downmix_to_mono(&interleaved, 2, &mut mono), 3);
        assert!(mono[0].abs() < 1e-6);
        assert!((mono[1] - 0.5).abs() < 1e-6);
        assert!((mono[2] - 0.4).abs() < 1e-5);

        // Mono input stays untouched.
        let mut same = [0.0f32; 2];
        assert_eq!(downmix_to_mono(&[0.25f32, -0.75], 1, &mut same), 2);
        assert_eq!(same, [0.25, -0.75]);

        // 4 channels: simple average.
        let quad = [1.0f32, 1.0, 1.0, 1.0, -1.0, -1.0, -1.0, -1.0];
        let mut qmono = [0.0f32; 2];
        assert_eq!(downmix_to_mono(&quad, 4, &mut qmono), 2);
        assert_eq!(qmono, [1.0, -1.0]);

        let mut stereo = [0.0f32; 6];
        assert_eq!(spread_mono(&[1.0, -0.5, 0.25], 2, &mut stereo), 3);
        assert_eq!(stereo, [1.0, 1.0, -0.5, -0.5, 0.25, 0.25]);
    }

    #[test]
    fn sample_format_conversions_scale_and_clamp() {
        assert_eq!(i16_to_f32(i16::MIN), -1.0);
        assert_eq!(i16_to_f32(0), 0.0);
        assert_eq!(i16_to_f32(16384), 0.5);
        assert_eq!(f32_to_i16(1.0), 32767);
        assert_eq!(f32_to_i16(-1.0), -32767);
        assert_eq!(f32_to_i16(0.0), 0);
        assert_eq!(f32_to_i16(5.0), 32767);
        assert_eq!(f32_to_i16(-5.0), -32767);
        assert_eq!(<f32 as F32ToSample>::from_f32(1.5), 1.0);
        assert_eq!(<f32 as F32ToSample>::from_f32(-1.5), -1.0);
        let zero_u16: u16 = F32ToSample::from_f32(0.0);
        assert_eq!(zero_u16, 32768);
        let full_u32: u32 = F32ToSample::from_f32(1.0);
        assert!(full_u32 >= 4_294_000_000);
        let one_i32: i32 = F32ToSample::from_f32(1.0);
        assert_eq!(one_i32, i32::MAX);
        assert_eq!(<i32 as SampleToF32>::to_f32(i32::MAX), 1.0);
    }

    #[test]
    fn capture_pipeline_48k_assembles_960_sample_frames_from_arbitrary_chunks() {
        // Filter bypassed so the raw sample conversion can be checked exactly.
        let mut pipeline = CapturePipeline::with_options(48000, 1, false).unwrap();
        assert!(!pipeline.is_resampling());
        assert!(!pipeline.highpass_enabled());
        assert_eq!(pipeline.resampler_delay_frames(), 0);

        let input: Vec<f32> = (0..1000).map(|i| ((i % 7) as f32 - 3.0) / 8.0).collect();
        let mut frames = Vec::new();
        pipeline.process(&input, |frame| frames.push(frame));
        assert_eq!(frames.len(), 1);
        for i in 0..FRAME_SAMPLES {
            assert_eq!(frames[0][i], f32_to_i16(input[i]));
        }
        // 40 samples were carried over from the first call.
        pipeline.process(&input[..920], |frame| frames.push(frame));
        assert_eq!(frames.len(), 2);
    }

    #[test]
    fn capture_pipeline_resamples_44100_to_48000_and_keeps_the_tone() {
        let mut pipeline = CapturePipeline::new(44100, 1).unwrap();
        assert!(pipeline.is_resampling());
        assert!(pipeline.resampler_delay_frames() < 4096);

        // 48000 input frames = 100 rubato chunks of 480.
        let input = sine_wave(48000, 44100, 1000.0, 0.5);
        let mut frames = Vec::new();
        pipeline.process(&input, |frame| frames.push(frame));
        let samples = frames_to_f32(&frames);
        // 48000 * 48000 / 44100 = 52244.9 samples ideal; the FFT resampler's
        // startup delay means the emitted count is a bit lower.
        assert!(
            samples.len() > 51_000 && samples.len() < 52_500,
            "unexpected output length {}",
            samples.len()
        );
        let hz = tone_hz(&samples, 48000, 2_000);
        assert!((hz - 1000.0).abs() < 30.0, "estimated tone {hz} Hz");
    }

    #[test]
    fn capture_pipeline_resamples_96000_to_48000_and_keeps_the_tone() {
        let mut pipeline = CapturePipeline::new(96000, 1).unwrap();
        assert!(pipeline.is_resampling());
        let input = sine_wave(96000, 96000, 1000.0, 0.5);
        let mut frames = Vec::new();
        pipeline.process(&input, |frame| frames.push(frame));
        let samples = frames_to_f32(&frames);
        assert!(
            (samples.len() as i64 - 48000).abs() < 150,
            "unexpected output length {}",
            samples.len()
        );
        let crossings = zero_crossings(&samples);
        assert!(
            (crossings as i64 - 2000).abs() < 40,
            "zero crossings {crossings}"
        );
        let hz = tone_hz(&samples, 48000, 2_000);
        assert!((hz - 1000.0).abs() < 30.0, "estimated tone {hz} Hz");
    }

    #[test]
    fn mono_resampler_reverse_48000_to_44100_keeps_the_tone() {
        let mut resampler = MonoResampler::new(48000, 44100, RESAMPLE_CHUNK_FRAMES).unwrap();
        let input = sine_wave(48000, 48000, 1000.0, 0.5);
        let mut output = Vec::new();
        for &sample in &input {
            resampler.push_sample(sample);
            while let Some(sample) = resampler.pop_sample() {
                output.push(sample);
            }
        }
        assert!(
            (output.len() as i64 - 44100).abs() < 150,
            "unexpected output length {}",
            output.len()
        );
        let hz = tone_hz(&output, 44100, 2_000);
        assert!((hz - 1000.0).abs() < 30.0, "estimated tone {hz} Hz");
    }

    #[test]
    fn playback_pipeline_48k_duplicates_mono_and_flags_underrun() {
        let ring = PlaybackRing::new(3);
        let mut frame = [0i16; FRAME_SAMPLES];
        for (i, slot) in frame.iter_mut().enumerate() {
            *slot = (i as i16) - 50;
        }
        assert!(ring.write_frame(&frame));

        let mut pipeline = PlaybackPipeline::new(48000, 2).unwrap();
        assert!(!pipeline.is_resampling());
        let mut out = vec![0f32; 480 * 2];
        assert!(!pipeline.fill(&mut out, &ring));
        assert_eq!(out[0], i16_to_f32(frame[0]));
        assert_eq!(out[1], i16_to_f32(frame[0]));
        assert_eq!(out[2], i16_to_f32(frame[1]));
        assert_eq!(out[3], i16_to_f32(frame[1]));

        let mut out2 = vec![0f32; 480 * 2];
        assert!(!pipeline.fill(&mut out2, &ring));
        assert_eq!(out2[0], i16_to_f32(frame[480]));
        assert_eq!(out2[1], i16_to_f32(frame[480]));

        // Ring is empty now: zeros and one underrun event for this callback.
        let mut out3 = vec![1.0f32; 480 * 2];
        assert!(pipeline.fill(&mut out3, &ring));
        assert!(out3.iter().all(|&value| value == 0.0));
        ring.note_underrun();
        assert_eq!(ring.stats().underruns, 1);
    }

    #[test]
    fn playback_pipeline_resamples_48000_to_44100_from_the_ring() {
        let ring = PlaybackRing::new(40);
        let source = sine_wave(30 * FRAME_SAMPLES, 48000, 1000.0, 0.5);
        for chunk in source.chunks_exact(FRAME_SAMPLES) {
            let mut frame = [0i16; FRAME_SAMPLES];
            for (slot, &value) in frame.iter_mut().zip(chunk) {
                *slot = f32_to_i16(value);
            }
            assert!(ring.write_frame(&frame));
        }
        let mut pipeline = PlaybackPipeline::new(44100, 2).unwrap();
        assert!(pipeline.is_resampling());
        let mut left = Vec::new();
        let mut out = vec![0.0f32; 441 * 2];
        for _ in 0..70 {
            let _short = pipeline.fill(&mut out, &ring);
            left.extend(out.chunks_exact(2).map(|pair| pair[0]));
        }
        // 30 frames * 960 samples = 28800 input samples → 26460 output samples.
        let expected = 26460usize;
        let take = expected.min(left.len());
        let hz = tone_hz(&left[..take], 44100, 2_000);
        assert!((hz - 1000.0).abs() < 30.0, "estimated tone {hz} Hz");
        assert!(left.iter().any(|&value| value != 0.0));
    }

    #[test]
    fn capture_pipeline_is_deterministic_across_real_callback_chunks_without_d2_spikes() {
        // Real callback chunk sizes observed on the Windows devices (frames per
        // callback, stereo): 448, 100, 441, 1000. Cycle them repeatedly.
        let pattern = [448usize, 100, 441, 1000];
        // Both with the 80 Hz DC-blocking high-pass on (default) and bypassed.
        for highpass in [true, false] {
            for rate in [44_100u32, 96_000, 48_000] {
                let total_frames: usize = pattern.iter().sum::<usize>() * 20;
                let mut interleaved = Vec::with_capacity(total_frames * 2);
                for i in 0..total_frames {
                    let t = i as f32 / rate as f32;
                    let sample = 0.5 * (2.0 * std::f32::consts::PI * 1000.0 * t).sin();
                    interleaved.push(sample); // left
                    interleaved.push(sample); // right (downmix average stays the same)
                }

                // Reference: the whole signal fed in a single call.
                let mut whole = CapturePipeline::with_options(rate, 2, highpass).unwrap();
                assert_eq!(whole.highpass_enabled(), highpass);
                let mut whole_out = Vec::new();
                whole.process(&interleaved, |frame| whole_out.push(frame));

                // Same signal fed in realistic callback-sized chunks.
                let mut chunked = CapturePipeline::with_options(rate, 2, highpass).unwrap();
                let mut chunked_out = Vec::new();
                let mut pos = 0usize;
                let mut chunk_index = 0usize;
                while pos < total_frames {
                    let frames = pattern[chunk_index % pattern.len()].min(total_frames - pos);
                    chunked.process(&interleaved[pos * 2..(pos + frames) * 2], |frame| {
                        chunked_out.push(frame)
                    });
                    pos += frames;
                    chunk_index += 1;
                }
                assert!(!whole_out.is_empty(), "rate {rate}: no output frames");
                assert_eq!(
                    chunked_out, whole_out,
                    "rate {rate} highpass {highpass}: chunked output differs from one-shot output"
                );

                // Second difference over every steady-state output sample
                // (including across frame boundaries). A chunk-boundary
                // discontinuity would be a huge spike. The first
                // `output_delay` output frames are the FFT resampler's startup
                // transient (silence → tone step, e.g. 320 frames at 44.1k);
                // the high-pass adds its own short step response after that, so
                // the steady-state window starts a bit later when it is on.
                let samples: Vec<f32> = whole_out
                    .iter()
                    .flat_map(|frame| frame.iter().map(|&s| f32::from(s)))
                    .collect();
                let skip = whole.resampler_delay_frames() + if highpass { 2_600 } else { 32 };
                let steady = &samples[skip.min(samples.len())..];
                let mut max_d2 = 0.0f32;
                let mut max_at = 0usize;
                for (index, window) in steady.windows(3).enumerate() {
                    let d2 = (window[2] - 2.0 * window[1] + window[0]).abs();
                    if d2 > max_d2 {
                        max_d2 = d2;
                        max_at = index + 1;
                    }
                }
                if max_d2 > 1500.0 {
                    let lo = max_at.saturating_sub(6);
                    let hi = (max_at + 7).min(steady.len());
                    eprintln!("  spike at steady sample {max_at}: {:?}", &steady[lo..hi]);
                }
                eprintln!(
                    "capture determinism rate {rate} highpass {highpass}: {} frames, {} samples, max |d2| = {max_d2}",
                    whole_out.len(),
                    samples.len()
                );
                // 1 kHz at amplitude 0.5 has |Δ²| ≈ A ω² ≈ 280 i16 units.
                // Generous headroom, but any chunk-boundary jump would be far
                // larger.
                assert!(
                    max_d2 < 2000.0,
                    "rate {rate}: second-difference spike {max_d2}"
                );
            }
        }
    }

    #[test]
    fn capture_pipeline_highpass_is_on_by_default_and_blocks_dc() {
        // A constant 0.3 after the mono mix: with the default high-pass the
        // steady output is ~0; with high-pass disabled the DC stays.
        let rate = 48_000usize;
        let total = rate * 2;
        let input: Vec<f32> = vec![0.3; total];

        let mut filtered = CapturePipeline::new(rate as u32, 1).unwrap();
        assert!(filtered.highpass_enabled());
        let mut frames = Vec::new();
        filtered.process(&input, |frame| frames.push(frame));
        let flat: Vec<f32> = frames
            .iter()
            .flat_map(|frame| frame.iter().map(|&s| f32::from(s) / 32768.0))
            .collect();
        let tail = &flat[flat.len() - rate / 2..];
        let filtered_mean = tail.iter().sum::<f32>() / tail.len() as f32;
        assert!(
            filtered_mean.abs() < 0.001,
            "DC tail mean after high-pass {filtered_mean}"
        );

        let mut raw = CapturePipeline::with_options(rate as u32, 1, false).unwrap();
        assert!(!raw.highpass_enabled());
        let mut raw_frames = Vec::new();
        raw.process(&input, |frame| raw_frames.push(frame));
        let raw_flat: Vec<f32> = raw_frames
            .iter()
            .flat_map(|frame| frame.iter().map(|&s| f32::from(s) / 32768.0))
            .collect();
        let raw_tail = &raw_flat[raw_flat.len() - rate / 2..];
        let raw_mean = raw_tail.iter().sum::<f32>() / raw_tail.len() as f32;
        assert!(
            (raw_mean - 0.3).abs() < 0.01,
            "bypassed DC mean shrank unexpectedly: {raw_mean}"
        );
    }
}
