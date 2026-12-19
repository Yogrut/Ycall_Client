//! Device descriptions, tuning knobs and the statistics snapshot.

/// How a default device was opened and converted to the 48 kHz mono pipeline.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    pub name: String,
    /// Sample rate the stream was actually opened at (native rate).
    pub sample_rate: u32,
    pub channels: u16,
    /// Human readable route, e.g. "48 kHz mono direct (no resampling)".
    pub route: String,
}

#[derive(Clone, Debug)]
pub struct AudioConfig {
    /// Capture queue capacity in 20 ms frames; a full queue drops the oldest.
    pub capture_queue_frames: usize,
    /// Playback ring capacity in 20 ms frames.
    pub playback_ring_frames: usize,
    /// Startup prefill / target water level of the playback ring, in frames.
    pub target_level_frames: usize,
    /// How often the playback ticker wakes to check the ring water level.
    pub ticker_poll_ms: u64,
    /// Diagnostic tap: copy raw interleaved callback samples (as f32) into a
    /// lock-free queue that `AudioIo::drain_raw_f32` can drain. Off by default;
    /// the callback only does one preallocated `ArrayQueue::push` per sample.
    pub raw_capture_tap: bool,
    /// Enable the 80 Hz second-order Butterworth high-pass (DC / infrasonic
    /// blocker) in the capture pipeline. On by default; `echo --no-highpass`
    /// turns it off for comparison.
    pub capture_highpass: bool,
    /// Optional input device name. `None` = default input device. When a name
    /// is given but not found, `AudioIo` falls back to the default device and
    /// records a warning (see `AudioIo::input_device_warning`).
    pub input_device: Option<String>,
    /// Optional output device name; same fallback rule as `input_device`.
    pub output_device: Option<String>,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            capture_queue_frames: 10,
            playback_ring_frames: 6,
            target_level_frames: 3,
            ticker_poll_ms: 5,
            raw_capture_tap: false,
            capture_highpass: true,
            input_device: None,
            output_device: None,
        }
    }
}

/// Snapshot of all audio counters and device information.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioStats {
    /// 20 ms frames produced by the capture callback (including dropped ones).
    pub captured_frames: u64,
    /// Frames dropped because the capture queue was full (oldest dropped).
    pub capture_dropped_frames: u64,
    /// Playback callbacks that ran short of ring samples (zeros filled).
    pub underruns: u64,
    /// Count of errors reported by the cpal stream error callbacks.
    pub stream_errors: u64,
    /// Per-kind breakdown of `stream_errors`: cpal `Xrun`.
    pub stream_errors_xrun: u64,
    /// Per-kind breakdown of `stream_errors`: cpal `DeviceChanged`.
    pub stream_errors_device_changed: u64,
    /// Per-kind breakdown of `stream_errors`: everything else.
    pub stream_errors_other: u64,
    /// Playback ring occupancy, in 20 ms frames.
    pub ring_level_frames: f32,
    pub ring_level_min_frames: f32,
    pub ring_level_max_frames: f32,
    /// Frames written into the playback ring by the ticker / playback producer.
    pub playback_written_frames: u64,
    /// Frames rejected because the playback ring had no room.
    pub playback_overflow_frames: u64,
    pub input: Option<DeviceInfo>,
    pub output: Option<DeviceInfo>,
    /// Actual frame counts of recent cpal callbacks (one frame = one sample per
    /// channel); these determine the device-side buffer latency.
    pub input_callback_frames_last: u32,
    pub input_callback_frames_min: u32,
    pub input_callback_frames_max: u32,
    pub output_callback_frames_last: u32,
    pub output_callback_frames_min: u32,
    pub output_callback_frames_max: u32,
    /// Total cpal data-callback invocations since the stream started (used by
    /// VoiceCall's stream-stall watchdog).
    pub input_callback_count: u64,
    pub output_callback_count: u64,
    /// Processing time measured around the body of each capture data callback.
    pub input_callback_timing: CallbackTimingStats,
    /// Processing time measured around the body of each playback data callback.
    pub output_callback_timing: CallbackTimingStats,
}

/// Per-callback processing-time counters (measured inside the cpal data
/// callbacks with `Instant::now()` and atomics only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallbackTimingStats {
    /// Number of callbacks recorded.
    pub count: u64,
    /// Sum of all callback durations in nanoseconds (average = total_ns / count).
    pub total_ns: u64,
    /// Longest single callback in nanoseconds.
    pub max_ns: u64,
    /// Callbacks whose duration exceeded half of their own buffer duration
    /// (`frames / sample_rate / 2`).
    pub over_half_count: u64,
}

impl CallbackTimingStats {
    pub fn avg_ns(&self) -> u64 {
        self.total_ns.checked_div(self.count).unwrap_or(0)
    }
}
