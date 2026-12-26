//! Opus encode/decode for the native voice transport: 48 kHz mono, 20 ms
//! (960-sample) frames, VoIP application. Audio devices, jitter buffers and
//! mixing are out of scope; every speaker gets their own [`VoiceDecoder`].
use crate::fec::FecConfig;
use opus_codec::{
    Application, Bitrate, Channels, Complexity, Decoder, Encoder, SampleRate, Signal,
};

pub const SAMPLE_RATE: u32 = 48_000;
pub const FRAME_SAMPLES: usize = 960;
pub const DEFAULT_BITRATE: i32 = 28_000;
/// The Server's `max_opus`: an upstream AUDIO payload must be 1..=960 bytes.
pub const MAX_OPUS_PAYLOAD: usize = 960;

pub struct VoiceEncoder {
    inner: Encoder,
}

impl VoiceEncoder {
    /// 48 kHz mono, 20 ms frames, VoIP application, 28 kbps by default.
    /// In-band FEC and DTX are off at this stage.
    pub fn new() -> Result<Self, String> {
        let mut inner = Encoder::new(SampleRate::Hz48000, Channels::Mono, Application::Voip)
            .map_err(|error| format!("无法创建 Opus 编码器：{error}"))?;
        inner
            .set_bitrate(Bitrate::Custom(DEFAULT_BITRATE))
            .map_err(|error| format!("无法设置 Opus 码率：{error}"))?;
        inner
            .set_inband_fec(false)
            .map_err(|error| format!("无法设置 Opus 带内 FEC：{error}"))?;
        inner
            .set_dtx(false)
            .map_err(|error| format!("无法设置 Opus DTX：{error}"))?;
        Ok(Self { inner })
    }

    pub fn set_bitrate(&mut self, bps: i32) -> Result<(), String> {
        if !(6_000..=510_000).contains(&bps) {
            return Err("Opus 码率必须在 6000 到 510000 bps 之间".into());
        }
        self.inner
            .set_bitrate(Bitrate::Custom(bps))
            .map_err(|error| format!("无法设置 Opus 码率：{error}"))
    }

    pub fn set_complexity(&mut self, value: u32) -> Result<(), String> {
        let complexity = Complexity::try_new(value)
            .ok_or_else(|| "Opus 复杂度必须在 0 到 10 之间".to_owned())?;
        self.inner
            .set_complexity(complexity)
            .map_err(|error| format!("无法设置 Opus 复杂度：{error}"))
    }

    pub fn set_inband_fec(&mut self, enabled: bool) -> Result<(), String> {
        self.inner
            .set_inband_fec(enabled)
            .map_err(|error| format!("无法设置 Opus 带内 FEC：{error}"))
    }

    pub fn set_packet_loss_perc(&mut self, perc: i32) -> Result<(), String> {
        if !(0..=100).contains(&perc) {
            return Err("Opus 预期丢包百分比必须在 0 到 100 之间".into());
        }
        self.inner
            .set_packet_loss_perc(perc)
            .map_err(|error| format!("无法设置 Opus 预期丢包百分比：{error}"))
    }

    pub fn set_dtx(&mut self, enabled: bool) -> Result<(), String> {
        self.inner
            .set_dtx(enabled)
            .map_err(|error| format!("无法设置 Opus DTX：{error}"))
    }

    /// Apply the P1 fixed-FEC policy: FEC off keeps the original 28 kbps
    /// path; FEC on uses the configured target bitrate, fixed loss hint and
    /// always keeps DTX off. Returns the bitrate actually requested.
    pub fn apply_fec(&mut self, config: &FecConfig) -> Result<(), String> {
        if config.enabled {
            self.set_bitrate(config.bitrate_bps)?;
            self.set_inband_fec(true)?;
            self.set_packet_loss_perc(i32::from(config.fixed_loss_perc))?;
        } else {
            self.set_bitrate(DEFAULT_BITRATE)?;
            self.set_inband_fec(false)?;
            self.set_packet_loss_perc(0)?;
        }
        self.set_dtx(false)
    }

    /// `true` = VBR (libopus default), `false` = CBR.
    pub fn set_vbr(&mut self, enabled: bool) -> Result<(), String> {
        self.inner
            .set_vbr(enabled)
            .map_err(|error| format!("无法设置 Opus VBR：{error}"))
    }

    /// Bias mode selection toward speech (`Signal::Voice`) or automatic.
    pub fn set_voice_signal(&mut self, voice: bool) -> Result<(), String> {
        self.inner
            .set_signal(if voice { Signal::Voice } else { Signal::Auto })
            .map_err(|error| format!("无法设置 Opus 信号类型：{error}"))
    }

    /// Encode one 20 ms frame. The output is 1..=960 bytes (the Server's
    /// upstream `max_opus`).
    pub fn encode(&mut self, pcm: &[i16; FRAME_SAMPLES]) -> Result<Vec<u8>, String> {
        let mut out = vec![0u8; MAX_OPUS_PAYLOAD * 4];
        let len = self
            .inner
            .encode(pcm, &mut out)
            .map_err(|error| format!("Opus 编码失败：{error}"))?;
        if len == 0 || len > MAX_OPUS_PAYLOAD {
            return Err(format!("Opus 编码包长度无效：{len}"));
        }
        out.truncate(len);
        Ok(out)
    }
}

pub struct VoiceDecoder {
    inner: Decoder,
}

impl VoiceDecoder {
    pub fn new() -> Result<Self, String> {
        let inner = Decoder::new(SampleRate::Hz48000, Channels::Mono)
            .map_err(|error| format!("无法创建 Opus 解码器：{error}"))?;
        Ok(Self { inner })
    }

    /// Decode one packet, or run packet-loss concealment when `packet` is
    /// `None` (libopus treats an empty input as a lost packet). Always returns
    /// 960 samples for the 20 ms frames used by this transport.
    pub fn decode(&mut self, packet: Option<&[u8]>) -> Result<[i16; FRAME_SAMPLES], String> {
        let mut out = [0i16; FRAME_SAMPLES];
        let len = self
            .inner
            .decode(packet.unwrap_or(&[]), &mut out, false)
            .map_err(|error| format!("Opus 解码失败：{error}"))?;
        if len != FRAME_SAMPLES {
            return Err(format!("Opus 解码采样数异常：{len}"));
        }
        Ok(out)
    }

    /// Recover the previous lost frame from the in-band FEC carried by the
    /// following packet (`opus_decode(..., decode_fec=1)`). The following
    /// packet still has to be decoded normally afterwards.
    pub fn decode_fec(&mut self, next_packet: &[u8]) -> Result<[i16; FRAME_SAMPLES], String> {
        let mut out = [0i16; FRAME_SAMPLES];
        let len = self
            .inner
            .decode(next_packet, &mut out, true)
            .map_err(|error| format!("Opus 带内 FEC 恢复失败：{error}"))?;
        if len != FRAME_SAMPLES {
            return Err(format!("Opus 带内 FEC 恢复采样数异常：{len}"));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_stream(frames: usize, hz: f64, amplitude: f64) -> Vec<i16> {
        (0..frames * FRAME_SAMPLES)
            .map(|i| {
                let t = i as f64 / f64::from(SAMPLE_RATE);
                (amplitude * (2.0 * std::f64::consts::PI * hz * t).sin()).round() as i16
            })
            .collect()
    }

    fn encode_stream(encoder: &mut VoiceEncoder, source: &[i16]) -> Vec<Vec<u8>> {
        source
            .chunks_exact(FRAME_SAMPLES)
            .map(|chunk| encoder.encode(chunk.try_into().unwrap()).unwrap())
            .collect()
    }

    fn decode_stream(decoder: &mut VoiceDecoder, packets: &[Vec<u8>]) -> Vec<i16> {
        let mut out = Vec::new();
        for packet in packets {
            out.extend_from_slice(&decoder.decode(Some(packet)).unwrap());
        }
        out
    }

    /// Source[t] should correspond to decoded[t + delay]. Positive delay means
    /// the decoded stream lags the source (codec look-ahead).
    fn best_delay(source: &[i16], decoded: &[i16], max_delay: isize) -> isize {
        let mut best = (0isize, f64::MIN);
        for delay in -max_delay..=max_delay {
            let (start, end) = overlap(source.len(), decoded.len(), delay);
            if end <= start {
                continue;
            }
            let mut sum = 0.0f64;
            for t in start..end {
                sum += f64::from(source[t]) * f64::from(decoded[(t as isize + delay) as usize]);
            }
            if sum > best.1 {
                best = (delay, sum);
            }
        }
        best.0
    }

    fn overlap(source_len: usize, decoded_len: usize, delay: isize) -> (usize, usize) {
        let start = if delay < 0 { (-delay) as usize } else { 0 };
        let end = (source_len as isize)
            .min(decoded_len as isize - delay)
            .max(0) as usize;
        (start, end)
    }

    fn snr_db(source: &[i16], decoded: &[i16], delay: isize) -> f64 {
        let (start, end) = overlap(source.len(), decoded.len(), delay);
        let mut signal = 0.0f64;
        let mut error = 0.0f64;
        for t in start..end {
            let s = f64::from(source[t]);
            let d = f64::from(decoded[(t as isize + delay) as usize]);
            signal += s * s;
            error += (s - d) * (s - d);
        }
        10.0 * (signal / error.max(1e-12)).log10()
    }

    #[test]
    fn encoding_fits_in_960_bytes_and_decoding_yields_960_samples() {
        let mut encoder = VoiceEncoder::new().unwrap();
        let mut decoder = VoiceDecoder::new().unwrap();
        let pcm: [i16; FRAME_SAMPLES] = sine_stream(1, 440.0, 12_000.0).try_into().unwrap();
        let packet = encoder.encode(&pcm).unwrap();
        assert!(!packet.is_empty());
        assert!(packet.len() <= MAX_OPUS_PAYLOAD);
        let decoded = decoder.decode(Some(&packet)).unwrap();
        assert_eq!(decoded.len(), FRAME_SAMPLES);
        assert!(decoded.iter().any(|&sample| sample != 0));
    }

    #[test]
    fn sine_roundtrip_snr_after_alignment_is_above_the_regression_threshold() {
        let frames = 50;
        let source = sine_stream(frames, 440.0, 12_000.0);
        let mut encoder = VoiceEncoder::new().unwrap();
        let mut decoder = VoiceDecoder::new().unwrap();
        let packets = encode_stream(&mut encoder, &source);
        assert!(
            packets
                .iter()
                .all(|p| !p.is_empty() && p.len() <= MAX_OPUS_PAYLOAD)
        );
        let decoded = decode_stream(&mut decoder, &packets);
        let delay = best_delay(&source, &decoded, 1_500);
        let snr = snr_db(&source, &decoded, delay);
        eprintln!("sine SNR = {snr:.2} dB (delay {delay} samples)");
        // Measured on Windows with opus-codec 0.2.0 / libopus 1.5.2: 23.15 dB.
        // Threshold = measured - ~3 dB, so another machine/codec build has
        // margin and the test is not pinned to the exact measured value.
        assert!(
            snr > 20.0,
            "sine roundtrip SNR too low: {snr:.2} dB at delay {delay}"
        );
    }

    #[test]
    fn plc_returns_960_samples_and_survives_repeated_loss() {
        let mut encoder = VoiceEncoder::new().unwrap();
        let mut decoder = VoiceDecoder::new().unwrap();
        let source = sine_stream(4, 330.0, 10_000.0);
        let packets = encode_stream(&mut encoder, &source);
        for packet in &packets {
            let pcm = decoder.decode(Some(packet)).unwrap();
            assert_eq!(pcm.len(), FRAME_SAMPLES);
        }
        for _ in 0..12 {
            let pcm = decoder.decode(None).unwrap();
            assert_eq!(pcm.len(), FRAME_SAMPLES);
        }
    }

    #[test]
    fn inband_fec_recovers_a_lost_frame_closer_than_plc() {
        // Speech-like low tone with a syllable envelope; bias mode selection
        // toward voice so libopus embeds in-band FEC (LBRR).
        let frames = 50;
        let mut source = sine_stream(frames, 210.0, 13_000.0);
        let with_envelope: Vec<i16> = source
            .iter()
            .enumerate()
            .map(|(i, &sample)| {
                let t = i as f64 / f64::from(SAMPLE_RATE);
                let envelope = if t.rem_euclid(0.25) < 0.20 { 1.0 } else { 0.05 };
                (f64::from(sample) * envelope).round() as i16
            })
            .collect();
        source = with_envelope;

        let mut encoder = VoiceEncoder::new().unwrap();
        encoder.set_inband_fec(true).unwrap();
        encoder.set_packet_loss_perc(20).unwrap();
        encoder.set_voice_signal(true).unwrap();
        let packets = encode_stream(&mut encoder, &source);

        // Frame 19 is inside a voiced syllable; measured on Windows with
        // libopus 1.5.2: FEC 41.35 dB vs PLC 13.80 dB.
        let lost = 19usize;
        let mut reference = VoiceDecoder::new().unwrap();
        let reference_pcm = decode_stream(&mut reference, &packets);
        let delay = best_delay(&source, &reference_pcm, 1_500);
        assert!(delay > 0 && delay < FRAME_SAMPLES as isize * (lost as isize));
        let original: Vec<i16> = source
            [(lost as isize * FRAME_SAMPLES as isize - delay) as usize..][..FRAME_SAMPLES]
            .to_vec();

        let mut fec_decoder = VoiceDecoder::new().unwrap();
        for packet in &packets[..lost] {
            fec_decoder.decode(Some(packet)).unwrap();
        }
        let recovered = fec_decoder.decode_fec(&packets[lost + 1]).unwrap();
        let _next = fec_decoder.decode(Some(&packets[lost + 1])).unwrap();

        let mut plc_decoder = VoiceDecoder::new().unwrap();
        for packet in &packets[..lost] {
            plc_decoder.decode(Some(packet)).unwrap();
        }
        let concealed = plc_decoder.decode(None).unwrap();

        let snr_without = snr_db(&original, &concealed, 0);
        let snr_fec = snr_db(&original, &recovered, 0);
        eprintln!("lost frame SNR: FEC {snr_fec:.2} dB vs PLC {snr_without:.2} dB (delay {delay})");
        assert_eq!(recovered.len(), FRAME_SAMPLES);
        assert!(
            snr_fec > snr_without + 3.0,
            "FEC recovery should beat PLC: {snr_fec:.2} dB vs {snr_without:.2} dB"
        );
    }

    #[test]
    fn apply_fec_configures_controls_and_restores_the_off_path() {
        let mut encoder = VoiceEncoder::new().unwrap();
        let on = FecConfig {
            enabled: true,
            fixed_loss_perc: 10,
            ..FecConfig::default()
        };
        encoder.apply_fec(&on).unwrap();
        assert!(encoder.inner.inband_fec().unwrap());
        assert_eq!(encoder.inner.packet_loss_perc().unwrap(), 10);
        assert!(!encoder.inner.dtx().unwrap());
        assert_eq!(encoder.inner.bitrate().unwrap(), Bitrate::Custom(32_000));

        let off = FecConfig {
            enabled: false,
            ..FecConfig::default()
        };
        encoder.apply_fec(&off).unwrap();
        assert!(!encoder.inner.inband_fec().unwrap());
        assert_eq!(encoder.inner.packet_loss_perc().unwrap(), 0);
        assert!(!encoder.inner.dtx().unwrap());
        assert_eq!(
            encoder.inner.bitrate().unwrap(),
            Bitrate::Custom(DEFAULT_BITRATE)
        );
    }
}
