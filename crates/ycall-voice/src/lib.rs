//! Ycall voice transport: Noise handshake over UDP, encrypted v2 audio frames,
//! Opus encode/decode for 48 kHz mono 20 ms frames, per-speaker jitter buffers
//! and a simple slot mixer. Audio devices are out of scope.
pub mod codec;
pub mod jitter;
pub mod mixer;
mod session;
mod wire;

pub use codec::{
    DEFAULT_BITRATE, FRAME_SAMPLES, MAX_OPUS_PAYLOAD, SAMPLE_RATE, VoiceDecoder, VoiceEncoder,
};
pub use jitter::{JitterBuffer, JitterConfig, JitterOutput, JitterPacket, JitterStats};
pub use mixer::{Mixer, MixerConfig, MixerStats, MixerTotals};
pub use session::{AudioFrame, VoiceSession};
