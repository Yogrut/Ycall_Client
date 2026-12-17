//! Ycall voice transport: Noise handshake over UDP and encrypted v2 audio frames.
//! Payloads are opaque bytes here; audio devices and Opus are out of scope.
mod session;
mod wire;

pub use session::{AudioFrame, VoiceSession};
