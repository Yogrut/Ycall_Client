//! Ycall voice transport: Noise handshake over UDP, encrypted v2 audio frames,
//! Opus encode/decode for 48 kHz mono 20 ms frames, per-speaker jitter buffers
//! and a simple slot mixer. Audio devices are out of scope.
mod arrival_dump;
pub mod call;
pub mod codec;
mod dump;
mod events;
pub mod fake_audio;
pub mod fec;
pub mod jitter;
pub mod mixer;
pub mod replay;
mod session;
mod wallclock;
mod wire;

pub use call::{
    CallAudio, CallAudioStats, CallConfig, CallPhase, CallState, CallStats, CallStreamError,
    CallTicker, LatencyEstimate, VadConfig, VoiceCall,
};
pub use codec::{
    DEFAULT_BITRATE, FRAME_SAMPLES, MAX_OPUS_PAYLOAD, SAMPLE_RATE, VoiceDecoder, VoiceEncoder,
};
pub use fake_audio::FakeAudio;
pub use fec::FecConfig;
pub use jitter::{JitterBuffer, JitterConfig, JitterOutput, JitterPacket, JitterStats, TargetMode};
pub use mixer::{Mixer, MixerConfig, MixerStats, MixerTotals};
pub use session::{AudioFrame, RttStats, VoiceSession};
