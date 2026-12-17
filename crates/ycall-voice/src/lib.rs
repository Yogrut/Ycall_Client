//! Ycall voice transport: Noise handshake over UDP, encrypted v2 audio frames,
//! and Opus encode/decode for 48 kHz mono 20 ms frames. Audio devices, jitter
//! buffers and mixing are out of scope.
pub mod codec;
mod session;
mod wire;

pub use codec::{
    DEFAULT_BITRATE, FRAME_SAMPLES, MAX_OPUS_PAYLOAD, SAMPLE_RATE, VoiceDecoder, VoiceEncoder,
};
pub use session::{AudioFrame, VoiceSession};
