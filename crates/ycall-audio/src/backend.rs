//! Windows device backend (cpal 0.18, WASAPI shared mode).
//!
//! Audio callback HARD RULE (also in the callback bodies): no heap allocation,
//! no mutex/condvar, no decoding, no network/file I/O. Callbacks only touch
//! preallocated buffers, atomics and the lock-free queues in `ring.rs`.
//! Encoding/decoding happens on the encoder thread; `Mixer::tick` runs on the
//! playback ticker thread, never inside an audio callback.

use crate::FRAME_SAMPLES;
use crate::convert::{CapturePipeline, F32ToSample, PlaybackPipeline, SampleToF32};
use crate::ring::{CaptureQueue, PlaybackRing, ticker_pull_budget};
use crate::stats::{AudioConfig, AudioStats, DeviceInfo};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig, SupportedStreamConfig};
use crossbeam_queue::ArrayQueue;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

struct Shared {
    capture: CaptureQueue,
    playback: PlaybackRing,
    raw_tap: Option<RawTap>,
    stream_errors: AtomicU64,
    in_cb_last: AtomicU32,
    in_cb_min: AtomicU32,
    in_cb_max: AtomicU32,
    out_cb_last: AtomicU32,
    out_cb_min: AtomicU32,
    out_cb_max: AtomicU32,
}

/// Diagnostic tap for `--dump-raw`: raw interleaved callback samples as f32.
const RAW_TAP_CAPACITY: usize = 480_000;

struct RawTap {
    queue: ArrayQueue<f32>,
    dropped: AtomicU64,
}

impl Shared {
    fn new(config: &AudioConfig) -> Self {
        let capture = CaptureQueue::new(config.capture_queue_frames);
        let playback = PlaybackRing::new(config.playback_ring_frames);
        playback.prefill_silence(config.target_level_frames);
        let raw_tap = config.raw_capture_tap.then(|| RawTap {
            queue: ArrayQueue::new(RAW_TAP_CAPACITY),
            dropped: AtomicU64::new(0),
        });
        Self {
            capture,
            playback,
            raw_tap,
            stream_errors: AtomicU64::new(0),
            in_cb_last: AtomicU32::new(0),
            in_cb_min: AtomicU32::new(u32::MAX),
            in_cb_max: AtomicU32::new(0),
            out_cb_last: AtomicU32::new(0),
            out_cb_min: AtomicU32::new(u32::MAX),
            out_cb_max: AtomicU32::new(0),
        }
    }
}

fn record_callback_frames(last: &AtomicU32, min: &AtomicU32, max: &AtomicU32, frames: u32) {
    last.store(frames, Ordering::Relaxed);
    min.fetch_min(frames, Ordering::Relaxed);
    max.fetch_max(frames, Ordering::Relaxed);
}

fn min_or_zero(value: u32) -> u32 {
    if value == u32::MAX { 0 } else { value }
}

struct Chosen {
    config: SupportedStreamConfig,
    route: String,
}

/// Prefer a configuration that natively supports 48000 Hz (mono first), so no
/// resampler is needed. Otherwise fall back to the default configuration and
/// resample in the callback.
fn pick_config(
    ranges: Result<Vec<cpal::SupportedStreamConfigRange>, cpal::Error>,
    default: Result<SupportedStreamConfig, cpal::Error>,
    what: &str,
) -> Result<Chosen, String> {
    let mut candidates: Vec<cpal::SupportedStreamConfigRange> = Vec::new();
    if let Ok(ranges) = ranges {
        for range in ranges {
            if range.min_sample_rate() <= 48_000 && range.max_sample_rate() >= 48_000 {
                candidates.push(range);
            }
        }
    }
    let preferred = candidates
        .iter()
        .find(|range| range.channels() == 1)
        .cloned()
        .or_else(|| candidates.into_iter().next());
    if let Some(range) = preferred {
        let config = range.with_sample_rate(48_000);
        let channels = config.channels();
        let route = if channels == 1 {
            format!("{what}: supported 48000 Hz mono 直连（无重采样）")
        } else {
            format!("{what}: supported 48000 Hz / {channels}ch 直连（无重采样，声道平均→单声道）")
        };
        return Ok(Chosen { config, route });
    }

    let config = default.map_err(|error| format!("无法获取默认{what}配置：{error}"))?;
    let rate = config.sample_rate();
    let channels = config.channels();
    let route = if rate == 48_000 {
        format!("{what}: 默认 48000 Hz / {channels}ch（无重采样）")
    } else {
        format!("{what}: 默认 {rate} Hz / {channels}ch → rubato Fft 重采样 → 48000 Hz 单声道")
    };
    Ok(Chosen { config, route })
}

fn build_input_dispatched(
    device: &cpal::platform::Device,
    format: SampleFormat,
    config: StreamConfig,
    channels: u16,
    shared: Arc<Shared>,
    pipeline: CapturePipeline,
) -> Result<cpal::platform::Stream, String> {
    match format {
        SampleFormat::F32 => build_input::<f32>(device, config, channels, shared, pipeline),
        SampleFormat::F64 => build_input::<f64>(device, config, channels, shared, pipeline),
        SampleFormat::I16 => build_input::<i16>(device, config, channels, shared, pipeline),
        SampleFormat::I32 => build_input::<i32>(device, config, channels, shared, pipeline),
        SampleFormat::I8 => build_input::<i8>(device, config, channels, shared, pipeline),
        SampleFormat::U8 => build_input::<u8>(device, config, channels, shared, pipeline),
        SampleFormat::U16 => build_input::<u16>(device, config, channels, shared, pipeline),
        SampleFormat::U32 => build_input::<u32>(device, config, channels, shared, pipeline),
        other => Err(format!("不支持的输入采样格式：{other:?}")),
    }
}

fn build_input<T>(
    device: &cpal::platform::Device,
    config: StreamConfig,
    channels: u16,
    shared: Arc<Shared>,
    mut pipeline: CapturePipeline,
) -> Result<cpal::platform::Stream, String>
where
    T: cpal::SizedSample + SampleToF32 + Send + 'static,
{
    let error_shared = shared.clone();
    let channel_count = channels.max(1) as usize;
    device
        .build_input_stream::<T, _, _>(
            config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                // HARD RULE: audio callback — no allocation, no locks, no
                // decoding, no network. Only preallocated state and atomics.
                record_callback_frames(
                    &shared.in_cb_last,
                    &shared.in_cb_min,
                    &shared.in_cb_max,
                    (data.len() / channel_count) as u32,
                );
                if let Some(tap) = &shared.raw_tap {
                    // Diagnostic tap only: lock-free push of the raw callback
                    // samples converted to f32 (no allocation).
                    for &sample in data {
                        if tap.queue.push(sample.to_f32()).is_err() {
                            tap.dropped.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                pipeline.process(data, |frame| shared.capture.push_frame(frame));
            },
            move |_error| {
                // cpal error callback: atomic increment only, no allocation.
                error_shared.stream_errors.fetch_add(1, Ordering::Relaxed);
            },
            None,
        )
        .map_err(|error| format!("无法创建采集流：{error}"))
}

fn build_output_dispatched(
    device: &cpal::platform::Device,
    format: SampleFormat,
    config: StreamConfig,
    channels: u16,
    shared: Arc<Shared>,
    pipeline: PlaybackPipeline,
) -> Result<cpal::platform::Stream, String> {
    match format {
        SampleFormat::F32 => build_output::<f32>(device, config, channels, shared, pipeline),
        SampleFormat::F64 => build_output::<f64>(device, config, channels, shared, pipeline),
        SampleFormat::I16 => build_output::<i16>(device, config, channels, shared, pipeline),
        SampleFormat::I32 => build_output::<i32>(device, config, channels, shared, pipeline),
        SampleFormat::I8 => build_output::<i8>(device, config, channels, shared, pipeline),
        SampleFormat::U8 => build_output::<u8>(device, config, channels, shared, pipeline),
        SampleFormat::U16 => build_output::<u16>(device, config, channels, shared, pipeline),
        SampleFormat::U32 => build_output::<u32>(device, config, channels, shared, pipeline),
        other => Err(format!("不支持的输出采样格式：{other:?}")),
    }
}

fn build_output<T>(
    device: &cpal::platform::Device,
    config: StreamConfig,
    channels: u16,
    shared: Arc<Shared>,
    mut pipeline: PlaybackPipeline,
) -> Result<cpal::platform::Stream, String>
where
    T: cpal::SizedSample + F32ToSample + Send + 'static,
{
    let error_shared = shared.clone();
    let channel_count = channels.max(1) as usize;
    device
        .build_output_stream::<T, _, _>(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                // HARD RULE: audio callback — no allocation, no locks, no
                // decoding, no network. Only preallocated state and atomics.
                record_callback_frames(
                    &shared.out_cb_last,
                    &shared.out_cb_min,
                    &shared.out_cb_max,
                    (data.len() / channel_count) as u32,
                );
                if pipeline.fill(data, &shared.playback) {
                    shared.playback.note_underrun();
                }
            },
            move |_error| {
                error_shared.stream_errors.fetch_add(1, Ordering::Relaxed);
            },
            None,
        )
        .map_err(|error| format!("无法创建播放流：{error}"))
}

/// Ticker thread handle: stops when dropped.
pub struct TickerHandle {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl TickerHandle {
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for TickerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Captured + playback streams, queues and statistics.
pub struct AudioIo {
    shared: Arc<Shared>,
    config: AudioConfig,
    input_info: Option<DeviceInfo>,
    output_info: Option<DeviceInfo>,
    input_delay_frames: usize,
    output_delay_frames: usize,
    _input_stream: Option<cpal::platform::Stream>,
    _output_stream: Option<cpal::platform::Stream>,
}

impl AudioIo {
    /// Open the default input and output devices (WASAPI shared mode), start
    /// the streams and prefill the playback ring to `target_level_frames`.
    pub fn start(config: AudioConfig) -> Result<Self, String> {
        Self::start_impl(config, true, true)
    }

    /// Open only the default output device. Used by the `--tone` diagnostic so
    /// the microphone is not opened at all.
    pub fn start_playback_only(config: AudioConfig) -> Result<Self, String> {
        Self::start_impl(config, false, true)
    }

    fn start_impl(
        config: AudioConfig,
        open_input: bool,
        open_output: bool,
    ) -> Result<Self, String> {
        let host = cpal::default_host();
        let shared = Arc::new(Shared::new(&config));

        let mut input_info = None;
        let mut input_stream = None;
        let mut input_delay_frames = 0usize;
        if open_input {
            let device = host
                .default_input_device()
                .ok_or_else(|| "找不到默认输入设备".to_owned())?;
            let name = device.to_string();
            let pick = pick_config(
                device.supported_input_configs().map(|iter| iter.collect()),
                device.default_input_config(),
                "输入",
            )?;
            let rate = pick.config.sample_rate();
            let channels = pick.config.channels();
            let format = pick.config.sample_format();
            let pipeline = CapturePipeline::with_options(rate, channels, config.capture_highpass)?;
            input_delay_frames = pipeline.resampler_delay_frames();
            let mut route = pick.route;
            if input_delay_frames > 0 {
                route.push_str(&format!("；重采样延迟 {input_delay_frames} 帧"));
            }
            let stream = build_input_dispatched(
                &device,
                format,
                pick.config.config(),
                channels,
                shared.clone(),
                pipeline,
            )?;
            stream
                .play()
                .map_err(|error| format!("无法启动采集流：{error}"))?;
            input_stream = Some(stream);
            input_info = Some(DeviceInfo {
                name,
                sample_rate: rate,
                channels,
                route,
            });
        }

        let mut output_info = None;
        let mut output_stream = None;
        let mut output_delay_frames = 0usize;
        if open_output {
            let device = host
                .default_output_device()
                .ok_or_else(|| "找不到默认输出设备".to_owned())?;
            let name = device.to_string();
            let pick = pick_config(
                device.supported_output_configs().map(|iter| iter.collect()),
                device.default_output_config(),
                "输出",
            )?;
            let rate = pick.config.sample_rate();
            let channels = pick.config.channels();
            let format = pick.config.sample_format();
            let pipeline = PlaybackPipeline::new(rate, channels)?;
            output_delay_frames = pipeline.resampler_delay_frames();
            let mut route = pick.route;
            if output_delay_frames > 0 {
                route.push_str(&format!("；重采样延迟 {output_delay_frames} 帧"));
            }
            let stream = build_output_dispatched(
                &device,
                format,
                pick.config.config(),
                channels,
                shared.clone(),
                pipeline,
            )?;
            stream
                .play()
                .map_err(|error| format!("无法启动播放流：{error}"))?;
            output_stream = Some(stream);
            output_info = Some(DeviceInfo {
                name,
                sample_rate: rate,
                channels,
                route,
            });
        }

        Ok(Self {
            shared,
            config,
            input_info,
            output_info,
            input_delay_frames,
            output_delay_frames,
            _input_stream: input_stream,
            _output_stream: output_stream,
        })
    }

    /// Encoder-thread side of capture: pop a complete 48 kHz mono 20 ms frame.
    pub fn try_recv_capture(&self) -> Option<[i16; FRAME_SAMPLES]> {
        self.shared.capture.pop_frame()
    }

    /// Push one 48 kHz mono 20 ms frame for playback (echo / mixer output).
    pub fn write_playback(&self, frame: &[i16; FRAME_SAMPLES]) -> bool {
        self.shared.playback.write_frame(frame)
    }

    /// Spawn the 20 ms playback puller: wake about every `ticker_poll_ms`,
    /// and only when the ring water level is below the target, call `tick()`
    /// and write one frame. This locks the Mixer cadence to the output device
    /// clock (a fixed wall-clock 20 ms timer would drift against it).
    pub fn spawn_ticker<F>(&self, mut tick: F) -> Result<TickerHandle, String>
    where
        F: FnMut() -> [i16; FRAME_SAMPLES] + Send + 'static,
    {
        let shared = self.shared.clone();
        let target = self.config.target_level_frames.max(1);
        let poll = Duration::from_millis(self.config.ticker_poll_ms.max(1));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let join = thread::Builder::new()
            .name("ycall-audio-ticker".into())
            .spawn(move || {
                while !stop_thread.load(Ordering::Relaxed) {
                    // Water level driven: only produce while below target.
                    // The while loop refills a short deficit immediately;
                    // otherwise the device drains one frame every 20 ms.
                    let budget = ticker_pull_budget(shared.playback.len_samples(), target);
                    for _ in 0..budget {
                        let frame = tick();
                        if !shared.playback.write_frame(&frame) {
                            break;
                        }
                    }
                    thread::sleep(poll);
                }
            })
            .map_err(|error| format!("无法启动播放定时线程：{error}"))?;
        Ok(TickerHandle {
            stop,
            join: Some(join),
        })
    }

    pub fn input_info(&self) -> Option<&DeviceInfo> {
        self.input_info.as_ref()
    }

    pub fn output_info(&self) -> Option<&DeviceInfo> {
        self.output_info.as_ref()
    }

    pub fn input_resampler_delay_frames(&self) -> usize {
        self.input_delay_frames
    }

    pub fn output_resampler_delay_frames(&self) -> usize {
        self.output_delay_frames
    }

    pub fn capture_queue_len(&self) -> usize {
        self.shared.capture.len()
    }

    /// Drain raw interleaved capture samples (f32) collected by the diagnostic
    /// tap (`AudioConfig::raw_capture_tap`). Called from a non-audio thread.
    pub fn drain_raw_f32(&self, out: &mut Vec<f32>) -> usize {
        let Some(tap) = &self.shared.raw_tap else {
            return 0;
        };
        let mut count = 0;
        while let Some(sample) = tap.queue.pop() {
            out.push(sample);
            count += 1;
        }
        count
    }

    pub fn raw_tap_dropped(&self) -> u64 {
        self.shared
            .raw_tap
            .as_ref()
            .map_or(0, |tap| tap.dropped.load(Ordering::Relaxed))
    }

    pub fn stats(&self) -> AudioStats {
        let capture = self.shared.capture.stats();
        let ring = self.shared.playback.stats();
        AudioStats {
            captured_frames: capture.pushed_frames,
            capture_dropped_frames: capture.dropped_frames,
            underruns: ring.underruns,
            stream_errors: self.shared.stream_errors.load(Ordering::Relaxed),
            ring_level_frames: ring.level_frames,
            ring_level_min_frames: ring.level_min_frames,
            ring_level_max_frames: ring.level_max_frames,
            playback_written_frames: ring.written_frames,
            playback_overflow_frames: ring.overflow_frames,
            input: self.input_info.clone(),
            output: self.output_info.clone(),
            input_callback_frames_last: self.shared.in_cb_last.load(Ordering::Relaxed),
            input_callback_frames_min: min_or_zero(self.shared.in_cb_min.load(Ordering::Relaxed)),
            input_callback_frames_max: self.shared.in_cb_max.load(Ordering::Relaxed),
            output_callback_frames_last: self.shared.out_cb_last.load(Ordering::Relaxed),
            output_callback_frames_min: min_or_zero(self.shared.out_cb_min.load(Ordering::Relaxed)),
            output_callback_frames_max: self.shared.out_cb_max.load(Ordering::Relaxed),
        }
    }

    pub fn close(self) {}
}
