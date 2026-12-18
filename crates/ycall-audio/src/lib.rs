//! Ycall audio device layer: capture to 48 kHz mono 20 ms frames and playback
//! from a 48 kHz mono ring buffer. Only the Windows backend touches devices.
//! The pure conversion/buffer logic builds and is tested on every platform.

pub mod config;
pub mod convert;
pub mod devices;
pub mod filter;
pub mod ring;
pub mod stats;

/// Samples in one 20 ms frame at 48 kHz.
pub const FRAME_SAMPLES: usize = 960;
/// Internal audio rate of the whole pipeline.
pub const TARGET_RATE: u32 = 48_000;

pub use convert::{CapturePipeline, PlaybackPipeline};
pub use devices::{DeviceList, resolve_device_index};
pub use filter::HighpassFilter;
pub use ring::{CaptureQueue, PlaybackRing};
pub use stats::{AudioConfig, AudioStats, CallbackTimingStats, DeviceInfo};

#[cfg(windows)]
mod backend;
#[cfg(windows)]
pub use backend::{AudioIo, TickerHandle, list_devices};
