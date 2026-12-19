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
use crate::stats::{AudioConfig, AudioStats, CallbackTimingStats, DeviceInfo};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig, SupportedStreamConfig};
use crossbeam_queue::ArrayQueue;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Shared {
    capture: CaptureQueue,
    playback: PlaybackRing,
    raw_tap: Option<RawTap>,
    stream_errors: AtomicU64,
    stream_errors_xrun: AtomicU64,
    stream_errors_device_changed: AtomicU64,
    stream_errors_other: AtomicU64,
    stream_error_log: StreamErrorLog,
    in_timing: CallbackTiming,
    out_timing: CallbackTiming,
    /// Set once all playback content has been written to the ring: callbacks
    /// that then run short of samples are draining silence, not underruns.
    playback_draining: AtomicBool,
    started: Instant,
    /// Wall-clock anchor matching `started`; lets events be printed with an
    /// absolute UTC timestamp without touching the callback path again.
    started_wall_ms: u64,
    in_cb_last: AtomicU32,
    in_cb_min: AtomicU32,
    in_cb_max: AtomicU32,
    out_cb_last: AtomicU32,
    out_cb_min: AtomicU32,
    out_cb_max: AtomicU32,
    in_cb_count: AtomicU64,
    out_cb_count: AtomicU64,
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
        let started = Instant::now();
        let started_wall_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0);
        let raw_tap = config.raw_capture_tap.then(|| RawTap {
            queue: ArrayQueue::new(RAW_TAP_CAPACITY),
            dropped: AtomicU64::new(0),
        });
        Self {
            capture,
            playback,
            raw_tap,
            stream_errors: AtomicU64::new(0),
            stream_errors_xrun: AtomicU64::new(0),
            stream_errors_device_changed: AtomicU64::new(0),
            stream_errors_other: AtomicU64::new(0),
            stream_error_log: StreamErrorLog::new(),
            in_timing: CallbackTiming::new(),
            out_timing: CallbackTiming::new(),
            playback_draining: AtomicBool::new(false),
            started,
            started_wall_ms,
            in_cb_last: AtomicU32::new(0),
            in_cb_min: AtomicU32::new(u32::MAX),
            in_cb_max: AtomicU32::new(0),
            out_cb_last: AtomicU32::new(0),
            out_cb_min: AtomicU32::new(u32::MAX),
            out_cb_max: AtomicU32::new(0),
            in_cb_count: AtomicU64::new(0),
            out_cb_count: AtomicU64::new(0),
        }
    }
}

const STREAM_INPUT: u8 = 0;
const STREAM_OUTPUT: u8 = 1;
const MAX_STREAM_ERROR_EVENTS: usize = 16;
const STREAM_ERROR_DESC_BYTES: usize = 256;

/// One preallocated stream-error slot. The cpal error callback only stores
/// atomics here (kind, stream direction, elapsed ms, description bytes).
struct StreamErrorSlot {
    /// 0 = empty, non-zero = published error-kind code (stored last with Release).
    kind: AtomicU8,
    stream: AtomicU8,
    elapsed_ms: AtomicU32,
    desc_len: AtomicU16,
    desc: [AtomicU8; STREAM_ERROR_DESC_BYTES],
}

/// Fixed-size, allocation-free log for cpal stream errors.
struct StreamErrorLog {
    next: AtomicU32,
    dropped: AtomicU32,
    slots: [StreamErrorSlot; MAX_STREAM_ERROR_EVENTS],
}

impl StreamErrorLog {
    fn new() -> Self {
        Self {
            next: AtomicU32::new(0),
            dropped: AtomicU32::new(0),
            slots: std::array::from_fn(|_| StreamErrorSlot {
                kind: AtomicU8::new(0),
                stream: AtomicU8::new(0),
                elapsed_ms: AtomicU32::new(0),
                desc_len: AtomicU16::new(0),
                desc: std::array::from_fn(|_| AtomicU8::new(0)),
            }),
        }
    }

    /// Called from a cpal error callback. Atomics only: no allocation, no lock.
    fn record(&self, kind: u8, stream: u8, elapsed_ms: u32, message: Option<&str>) {
        let index = self.next.fetch_add(1, Ordering::Relaxed) as usize;
        if index >= MAX_STREAM_ERROR_EVENTS {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let slot = &self.slots[index];
        slot.stream.store(stream, Ordering::Relaxed);
        slot.elapsed_ms.store(elapsed_ms, Ordering::Relaxed);
        let mut len = 0usize;
        if let Some(text) = message {
            let mut end = text.len().min(STREAM_ERROR_DESC_BYTES);
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            for (i, &byte) in text.as_bytes()[..end].iter().enumerate() {
                slot.desc[i].store(byte, Ordering::Relaxed);
            }
            len = end;
        }
        slot.desc_len.store(len as u16, Ordering::Relaxed);
        // Publish the valid marker last (readers load it with Acquire).
        slot.kind.store(kind, Ordering::Release);
    }
}

/// cpal 0.18 `ErrorKind` → stable small code for the atomic slot.
fn stream_error_kind_code(kind: cpal::ErrorKind) -> u8 {
    use cpal::ErrorKind as K;
    match kind {
        K::DeviceBusy => 1,
        K::DeviceChanged => 2,
        K::DeviceNotAvailable => 3,
        K::HostUnavailable => 4,
        K::InvalidInput => 5,
        K::PermissionDenied => 6,
        K::RealtimeDenied => 7,
        K::ResourceExhausted => 8,
        K::StreamInvalidated => 9,
        K::UnsupportedConfig => 10,
        K::UnsupportedOperation => 11,
        K::Xrun => 12,
        K::BackendError => 13,
        K::Other => 14,
        _ => 15,
    }
}

fn stream_error_kind_name(code: u8) -> &'static str {
    match code {
        1 => "DeviceBusy",
        2 => "DeviceChanged",
        3 => "DeviceNotAvailable",
        4 => "HostUnavailable",
        5 => "InvalidInput",
        6 => "PermissionDenied",
        7 => "RealtimeDenied",
        8 => "ResourceExhausted",
        9 => "StreamInvalidated",
        10 => "UnsupportedConfig",
        11 => "UnsupportedOperation",
        12 => "Xrun",
        13 => "BackendError",
        14 => "Other",
        _ => "UnknownVariant",
    }
}

/// Count one cpal stream error in the total and its kind bucket. Atomics only
/// (called from the error callbacks); `Xrun` = 12 and `DeviceChanged` = 2.
fn note_stream_error(shared: &Shared, code: u8) {
    shared.stream_errors.fetch_add(1, Ordering::Relaxed);
    let counter = match code {
        12 => &shared.stream_errors_xrun,
        2 => &shared.stream_errors_device_changed,
        _ => &shared.stream_errors_other,
    };
    counter.fetch_add(1, Ordering::Relaxed);
}

/// One stream error recorded in the callback, decoded outside it.
#[derive(Clone, Debug)]
pub struct StreamErrorEvent {
    /// cpal `ErrorKind` variant name (e.g. `DeviceNotAvailable`, `BackendError`).
    pub kind: &'static str,
    /// `"输入"` or `"输出"`.
    pub stream: &'static str,
    /// Milliseconds since the audio streams were created.
    pub elapsed_ms: u32,
    /// Wall-clock time of the error (UTC ms since the Unix epoch), derived
    /// from the stream-start wall anchor plus `elapsed_ms`.
    pub wall_unix_ms: u64,
    /// cpal's description text (`cpal::Error::message()`), if any.
    pub message: Option<String>,
}

fn record_callback_frames(last: &AtomicU32, min: &AtomicU32, max: &AtomicU32, frames: u32) {
    last.store(frames, Ordering::Relaxed);
    min.fetch_min(frames, Ordering::Relaxed);
    max.fetch_max(frames, Ordering::Relaxed);
}

/// Per-callback processing time measured inside the cpal data callbacks.
/// Only atomics: no allocation, no locks.
struct CallbackTiming {
    count: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
    over_half_count: AtomicU64,
}

impl CallbackTiming {
    fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            total_ns: AtomicU64::new(0),
            max_ns: AtomicU64::new(0),
            over_half_count: AtomicU64::new(0),
        }
    }

    /// `half_buffer_ns` is half of *this* callback's own buffer duration:
    /// `frames / sample_rate / 2`.
    #[inline]
    fn record(&self, elapsed_ns: u64, half_buffer_ns: u64) {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.total_ns.fetch_add(elapsed_ns, Ordering::Relaxed);
        self.max_ns.fetch_max(elapsed_ns, Ordering::Relaxed);
        if elapsed_ns > half_buffer_ns {
            self.over_half_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn snapshot(&self) -> CallbackTimingStats {
        CallbackTimingStats {
            count: self.count.load(Ordering::Relaxed),
            total_ns: self.total_ns.load(Ordering::Relaxed),
            max_ns: self.max_ns.load(Ordering::Relaxed),
            over_half_count: self.over_half_count.load(Ordering::Relaxed),
        }
    }
}

fn min_or_zero(value: u32) -> u32 {
    if value == u32::MAX { 0 } else { value }
}

struct Chosen {
    config: SupportedStreamConfig,
    route: String,
    /// Multi-line diagnostics: default config, full supported-config list and
    /// the finally chosen config/format.
    details: String,
}

fn format_kind(format: SampleFormat) -> crate::config::SampleFormatKind {
    use crate::config::SampleFormatKind as K;
    match format {
        SampleFormat::F32 => K::F32,
        SampleFormat::F64 => K::F64,
        SampleFormat::I32 => K::I32,
        SampleFormat::I16 => K::I16,
        SampleFormat::I24 => K::I24,
        SampleFormat::I64 => K::I64,
        SampleFormat::I8 => K::I8,
        SampleFormat::U8 => K::U8,
        SampleFormat::U16 => K::U16,
        SampleFormat::U24 => K::U24,
        SampleFormat::U32 => K::U32,
        SampleFormat::U64 => K::U64,
        _ => K::Other,
    }
}

/// Map cpal's device config data into the pure `config::pick_config` logic
/// and build the chosen `SupportedStreamConfig`, its route string and a
/// diagnostics report (default config, full supported list, chosen config).
fn resolve_config(
    ranges: Result<Vec<cpal::SupportedStreamConfigRange>, cpal::Error>,
    default: Result<SupportedStreamConfig, cpal::Error>,
    what: &str,
    kind: &str,
) -> Result<Chosen, String> {
    use crate::config::{self, SelectionSource};

    let ranges = ranges.unwrap_or_default();
    let default_ok = default.as_ref().ok().copied();
    let default_view = default_ok.map(|d| config::DefaultConfig {
        channels: d.channels(),
        sample_rate: d.sample_rate(),
        sample_format: format_kind(d.sample_format()),
    });
    let range_views: Vec<config::ConfigRange> = ranges
        .iter()
        .map(|r| config::ConfigRange {
            channels: r.channels(),
            min_sample_rate: r.min_sample_rate(),
            max_sample_rate: r.max_sample_rate(),
            sample_format: format_kind(r.sample_format()),
        })
        .collect();
    let selection = config::pick_config(&range_views, default_view.as_ref())
        .ok_or_else(|| format!("{what}: 没有可用的音频配置（无默认配置也无支持配置）"))?;

    let (config, source_label) = match selection.source {
        SelectionSource::Default => {
            let config = default.map_err(|error| format!("无法获取默认{what}配置：{error}"))?;
            (config, "默认配置".to_owned())
        }
        SelectionSource::Supported(index) => {
            let config = ranges[index].with_sample_rate(selection.sample_rate);
            (config, format!("supported_{kind}_configs[{index}]"))
        }
    };
    let rate = config.sample_rate();
    let channels = config.channels();
    let format_name = format_kind(config.sample_format()).name();

    let route = match selection.source {
        SelectionSource::Default => {
            if rate == 48_000 {
                format!(
                    "{what}: 默认 48000 Hz / {channels}ch / {format_name}（无重采样，保持系统混音格式）"
                )
            } else {
                format!(
                    "{what}: 默认 {rate} Hz / {channels}ch / {format_name} → rubato Fft 重采样 → 48000 Hz 单声道"
                )
            }
        }
        SelectionSource::Supported(_) => {
            if channels == 1 {
                format!("{what}: supported 48000 Hz mono / {format_name} 直连（无重采样）")
            } else {
                format!(
                    "{what}: supported 48000 Hz / {channels}ch / {format_name} 直连（无重采样，声道平均→单声道）"
                )
            }
        }
    };

    let mut details = String::new();
    match default_ok {
        Some(d) => details.push_str(&format!(
            "默认配置: {} Hz / {} ch / {}\n",
            d.sample_rate(),
            d.channels(),
            format_kind(d.sample_format()).name()
        )),
        None => details.push_str("默认配置: （获取失败）\n"),
    }
    details.push_str(&format!(
        "supported_{kind}_configs（{} 项）:\n",
        ranges.len()
    ));
    for (index, range) in ranges.iter().enumerate() {
        details.push_str(&format!(
            "  [{index}] {} ch, {}–{} Hz, {}\n",
            range.channels(),
            range.min_sample_rate(),
            range.max_sample_rate(),
            format_kind(range.sample_format()).name()
        ));
    }
    details.push_str(&format!(
        "最终选中: {source_label} → {} Hz / {} ch / {}\n",
        rate, channels, format_name
    ));

    Ok(Chosen {
        config,
        route,
        details,
    })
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
    let sample_rate = config.sample_rate;
    device
        .build_input_stream::<T, _, _>(
            config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                let callback_start = Instant::now();
                // HARD RULE: audio callback — no allocation, no locks, no
                // decoding, no network. Only preallocated state and atomics.
                let callback_frames = (data.len() / channel_count) as u32;
                shared.in_cb_count.fetch_add(1, Ordering::Relaxed);
                record_callback_frames(
                    &shared.in_cb_last,
                    &shared.in_cb_min,
                    &shared.in_cb_max,
                    callback_frames,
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
                // Callback processing time vs this callback's own buffer
                // duration (frames / sample_rate); atomics only.
                let elapsed_ns = callback_start.elapsed().as_nanos() as u64;
                let half_buffer_ns =
                    u64::from(callback_frames) * 1_000_000_000 / (2 * u64::from(sample_rate));
                shared.in_timing.record(elapsed_ns, half_buffer_ns);
            },
            move |error: cpal::Error| {
                // cpal error callback: atomics only, no allocation. The error
                // kind, stream direction, elapsed time and cpal's description
                // text are copied into a preallocated fixed slot; formatting
                // and printing happen outside the callback.
                let code = stream_error_kind_code(error.kind());
                note_stream_error(&error_shared, code);
                error_shared.stream_error_log.record(
                    code,
                    STREAM_INPUT,
                    error_shared.started.elapsed().as_millis() as u32,
                    error.message(),
                );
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
    let sample_rate = config.sample_rate;
    device
        .build_output_stream::<T, _, _>(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                let callback_start = Instant::now();
                // HARD RULE: audio callback — no allocation, no locks, no
                // decoding, no network. Only preallocated state and atomics.
                let callback_frames = (data.len() / channel_count) as u32;
                shared.out_cb_count.fetch_add(1, Ordering::Relaxed);
                record_callback_frames(
                    &shared.out_cb_last,
                    &shared.out_cb_min,
                    &shared.out_cb_max,
                    callback_frames,
                );
                if pipeline.fill(data, &shared.playback)
                    && !shared.playback_draining.load(Ordering::Acquire)
                {
                    shared.playback.note_underrun();
                }
                // Record the post-drain level so level_min_frames reflects the
                // low water the listener actually sees between producer writes.
                shared.playback.record_level();
                let elapsed_ns = callback_start.elapsed().as_nanos() as u64;
                let half_buffer_ns =
                    u64::from(callback_frames) * 1_000_000_000 / (2 * u64::from(sample_rate));
                shared.out_timing.record(elapsed_ns, half_buffer_ns);
            },
            move |error: cpal::Error| {
                // cpal error callback: atomics only, no allocation (see input).
                let code = stream_error_kind_code(error.kind());
                note_stream_error(&error_shared, code);
                error_shared.stream_error_log.record(
                    code,
                    STREAM_OUTPUT,
                    error_shared.started.elapsed().as_millis() as u32,
                    error.message(),
                );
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

/// Enumerate the default host's input/output device names (in cpal order).
pub fn list_devices() -> crate::devices::DeviceList {
    let host = cpal::default_host();
    let inputs = host
        .input_devices()
        .map(|iter| iter.map(|device| device.to_string()).collect())
        .unwrap_or_default();
    let outputs = host
        .output_devices()
        .map(|iter| iter.map(|device| device.to_string()).collect())
        .unwrap_or_default();
    crate::devices::DeviceList { inputs, outputs }
}

/// Resolve the input device: by exact name if requested and found, else the
/// default input device (with a warning when a requested name was missing).
fn select_input_device(
    host: &cpal::platform::Host,
    requested: Option<&str>,
) -> Result<(cpal::platform::Device, Option<String>), String> {
    let requested = requested.map(str::trim).filter(|name| !name.is_empty());
    let devices: Vec<cpal::platform::Device> = host
        .input_devices()
        .map(|iter| iter.collect())
        .unwrap_or_default();
    let names: Vec<String> = devices.iter().map(|device| device.to_string()).collect();
    if let Some(index) = crate::devices::resolve_device_index(&names, requested) {
        return Ok((
            devices.into_iter().nth(index).expect("index in range"),
            None,
        ));
    }
    let Some(default_device) = host.default_input_device() else {
        return Err(match requested {
            Some(name) => format!("找不到输入设备 \"{name}\"，也没有默认输入设备"),
            None => "找不到默认输入设备".to_owned(),
        });
    };
    let warning = requested.map(|name| {
        format!(
            "找不到输入设备 \"{name}\"，回退默认输入设备 \"{default_device}\"；可用输入设备: {}",
            if names.is_empty() {
                "（无）".to_owned()
            } else {
                names.join("、")
            }
        )
    });
    Ok((default_device, warning))
}

/// Same as `select_input_device`, for the output side.
fn select_output_device(
    host: &cpal::platform::Host,
    requested: Option<&str>,
) -> Result<(cpal::platform::Device, Option<String>), String> {
    let requested = requested.map(str::trim).filter(|name| !name.is_empty());
    let devices: Vec<cpal::platform::Device> = host
        .output_devices()
        .map(|iter| iter.collect())
        .unwrap_or_default();
    let names: Vec<String> = devices.iter().map(|device| device.to_string()).collect();
    if let Some(index) = crate::devices::resolve_device_index(&names, requested) {
        return Ok((
            devices.into_iter().nth(index).expect("index in range"),
            None,
        ));
    }
    let Some(default_device) = host.default_output_device() else {
        return Err(match requested {
            Some(name) => format!("找不到输出设备 \"{name}\"，也没有默认输出设备"),
            None => "找不到默认输出设备".to_owned(),
        });
    };
    let warning = requested.map(|name| {
        format!(
            "找不到输出设备 \"{name}\"，回退默认输出设备 \"{default_device}\"；可用输出设备: {}",
            if names.is_empty() {
                "（无）".to_owned()
            } else {
                names.join("、")
            }
        )
    });
    Ok((default_device, warning))
}

/// Captured + playback streams, queues and statistics.
pub struct AudioIo {
    shared: Arc<Shared>,
    config: AudioConfig,
    input_info: Option<DeviceInfo>,
    output_info: Option<DeviceInfo>,
    input_config_details: String,
    output_config_details: String,
    input_device_warning: Option<String>,
    output_device_warning: Option<String>,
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

    /// Open only the default input device (no output stream). Used by
    /// `echo --record-play`: recording never opens the playback device.
    pub fn start_capture_only(config: AudioConfig) -> Result<Self, String> {
        Self::start_impl(config, true, false)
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
        let mut input_config_details = String::new();
        let mut input_device_warning: Option<String> = None;
        let mut input_delay_frames = 0usize;
        if open_input {
            let (device, warning) = select_input_device(&host, config.input_device.as_deref())?;
            input_device_warning = warning;
            let name = device.to_string();
            let pick = resolve_config(
                device.supported_input_configs().map(|iter| iter.collect()),
                device.default_input_config(),
                "输入",
                "input",
            )?;
            let rate = pick.config.sample_rate();
            let channels = pick.config.channels();
            let format = pick.config.sample_format();
            let pipeline = CapturePipeline::with_options(rate, channels, config.capture_highpass)?;
            input_delay_frames = pipeline.resampler_delay_frames();
            let mut route = pick.route;
            input_config_details = pick.details;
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
        let mut output_config_details = String::new();
        let mut output_device_warning: Option<String> = None;
        let mut output_delay_frames = 0usize;
        if open_output {
            let (device, warning) = select_output_device(&host, config.output_device.as_deref())?;
            output_device_warning = warning;
            let name = device.to_string();
            let pick = resolve_config(
                device.supported_output_configs().map(|iter| iter.collect()),
                device.default_output_config(),
                "输出",
                "output",
            )?;
            let rate = pick.config.sample_rate();
            let channels = pick.config.channels();
            let format = pick.config.sample_format();
            let pipeline = PlaybackPipeline::new(rate, channels)?;
            output_delay_frames = pipeline.resampler_delay_frames();
            let mut route = pick.route;
            output_config_details = pick.details;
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
            input_config_details,
            output_config_details,
            input_device_warning,
            output_device_warning,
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
    ///
    /// `tick` returns `Some(frame)` while it has content; returning `None`
    /// ends the ticker thread (used for finite playback such as `--play` and
    /// `--record-play`). A live Mixer would keep returning `Some(frame)`.
    pub fn spawn_ticker<F>(&self, mut tick: F) -> Result<TickerHandle, String>
    where
        F: FnMut() -> Option<[i16; FRAME_SAMPLES]> + Send + 'static,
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
                    let mut exhausted = false;
                    for _ in 0..budget {
                        let Some(frame) = tick() else {
                            exhausted = true;
                            break;
                        };
                        if !shared.playback.write_frame(&frame) {
                            break;
                        }
                    }
                    if exhausted {
                        break;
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

    /// Multi-line diagnostics for the input stream: default config, full
    /// `supported_input_configs` list and the finally chosen config/format.
    /// Empty when the input stream was not opened.
    pub fn input_config_details(&self) -> &str {
        &self.input_config_details
    }

    /// Same as `input_config_details`, for the output stream.
    pub fn output_config_details(&self) -> &str {
        &self.output_config_details
    }

    /// Fallback warning when a requested input device name was not found and
    /// the default input device was used instead.
    pub fn input_device_warning(&self) -> Option<&str> {
        self.input_device_warning.as_deref()
    }

    /// Same as `input_device_warning`, for the output side.
    pub fn output_device_warning(&self) -> Option<&str> {
        self.output_device_warning.as_deref()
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

    /// Mark playback content as fully written to the ring. After this, output
    /// callbacks that run short of samples are just draining the final tail
    /// (zero-filled), so they are no longer counted as underruns.
    pub fn begin_playback_drain(&self) {
        self.shared.playback_draining.store(true, Ordering::Release);
    }

    /// Stop and drop the output stream (if any) while keeping the shared
    /// statistics readable. Used to finish playback as soon as the ring has
    /// drained, before the next callback could run.
    pub fn stop_output_stream(&mut self) {
        self._output_stream = None;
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

    /// Stream errors recorded in the cpal error callbacks: kind, input/output
    /// stream, elapsed time and cpal's description text (decoded outside the
    /// callback). Sorted by elapsed time.
    pub fn stream_error_events(&self) -> Vec<StreamErrorEvent> {
        let mut events = Vec::new();
        for slot in &self.shared.stream_error_log.slots {
            let kind = slot.kind.load(Ordering::Acquire);
            if kind == 0 {
                continue;
            }
            let stream = if slot.stream.load(Ordering::Relaxed) == STREAM_OUTPUT {
                "输出"
            } else {
                "输入"
            };
            let elapsed_ms = slot.elapsed_ms.load(Ordering::Relaxed);
            let len =
                usize::from(slot.desc_len.load(Ordering::Relaxed)).min(STREAM_ERROR_DESC_BYTES);
            let bytes: Vec<u8> = slot.desc[..len]
                .iter()
                .map(|byte| byte.load(Ordering::Relaxed))
                .collect();
            let message = if bytes.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&bytes).into_owned())
            };
            events.push(StreamErrorEvent {
                kind: stream_error_kind_name(kind),
                stream,
                elapsed_ms,
                wall_unix_ms: self
                    .shared
                    .started_wall_ms
                    .saturating_add(u64::from(elapsed_ms)),
                message,
            });
        }
        events.sort_by_key(|event| event.elapsed_ms);
        events
    }

    /// Stream-error records dropped because the fixed event log was full.
    pub fn stream_error_events_dropped(&self) -> u32 {
        self.shared.stream_error_log.dropped.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> AudioStats {
        let capture = self.shared.capture.stats();
        let ring = self.shared.playback.stats();
        AudioStats {
            captured_frames: capture.pushed_frames,
            capture_dropped_frames: capture.dropped_frames,
            underruns: ring.underruns,
            stream_errors: self.shared.stream_errors.load(Ordering::Relaxed),
            stream_errors_xrun: self.shared.stream_errors_xrun.load(Ordering::Relaxed),
            stream_errors_device_changed: self
                .shared
                .stream_errors_device_changed
                .load(Ordering::Relaxed),
            stream_errors_other: self.shared.stream_errors_other.load(Ordering::Relaxed),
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
            input_callback_timing: self.shared.in_timing.snapshot(),
            output_callback_timing: self.shared.out_timing.snapshot(),
            input_callback_count: self.shared.in_cb_count.load(Ordering::Relaxed),
            output_callback_count: self.shared.out_cb_count.load(Ordering::Relaxed),
        }
    }

    pub fn close(self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_error_kind_codes_lock_cpal_xrun_and_device_changed() {
        // The per-kind counters and the fixed error-slot codes depend on these
        // numbers. Lock them to the cpal enum variants: Xrun = 12,
        // DeviceChanged = 2 (anything else lands in the "other" bucket).
        assert_eq!(stream_error_kind_code(cpal::ErrorKind::Xrun), 12);
        assert_eq!(stream_error_kind_code(cpal::ErrorKind::DeviceChanged), 2);
        assert_eq!(stream_error_kind_name(12), "Xrun");
        assert_eq!(stream_error_kind_name(2), "DeviceChanged");
        assert_eq!(stream_error_kind_code(cpal::ErrorKind::BackendError), 13);
        assert_eq!(stream_error_kind_name(13), "BackendError");
    }

    #[test]
    fn note_stream_error_buckets_xrun_and_device_changed_by_code() {
        use std::sync::atomic::Ordering;

        let shared = Shared::new(&AudioConfig::default());
        note_stream_error(&shared, 12);
        note_stream_error(&shared, 2);
        note_stream_error(
            &shared,
            stream_error_kind_code(cpal::ErrorKind::BackendError),
        );
        assert_eq!(shared.stream_errors.load(Ordering::Relaxed), 3);
        assert_eq!(shared.stream_errors_xrun.load(Ordering::Relaxed), 1);
        assert_eq!(
            shared.stream_errors_device_changed.load(Ordering::Relaxed),
            1
        );
        assert_eq!(shared.stream_errors_other.load(Ordering::Relaxed), 1);
    }
}
