//! v2 wire framing: 20-byte clear header, explicit big-endian nonce and the
//! stateless Noise ciphertext, plus the encrypted AUDIO inner layouts.
use crate::AudioFrame;

pub(crate) const VERSION: u8 = 2;
pub(crate) const HEADER: usize = 20;
pub(crate) const AUTH: u8 = 0;
pub(crate) const READY: u8 = 1;
pub(crate) const AUDIO: u8 = 2;
pub(crate) const PING: u8 = 3;
#[allow(dead_code)]
pub(crate) const PONG: u8 = 4;
pub(crate) const CODEC_OPUS: u8 = 0;
pub(crate) const REPLAY_WINDOW: u64 = 256;

/// "YC", version 2, kind, and the 16-byte voice UUID.
pub(crate) fn header(id: &[u8; 16], kind: u8) -> [u8; HEADER] {
    let mut out = [0u8; HEADER];
    out[..4].copy_from_slice(&[b'Y', b'C', VERSION, kind]);
    out[4..].copy_from_slice(id);
    out
}

pub(crate) fn parse_header(packet: &[u8]) -> Option<(u8, &[u8; 16])> {
    if packet.len() < HEADER || packet[..3] != [b'Y', b'C', VERSION] {
        return None;
    }
    let id: &[u8; 16] = packet[4..HEADER].try_into().ok()?;
    Some((packet[3], id))
}

/// Upstream AUDIO: type 2, codec 0, sequence, timestamp, opaque payload.
pub(crate) fn encode_audio(seq: u16, ts: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&[AUDIO, CODEC_OPUS]);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&ts.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Downstream AUDIO: type 2, slot, priority, codec, epoch u16, sequence u16,
/// timestamp u32, opaque payload. Anything else (PONG/READY/unknown) is None.
pub(crate) fn decode_downlink(plain: &[u8], max_opus: usize) -> Option<AudioFrame> {
    if plain.len() < 12 || plain[0] != AUDIO || plain[3] != CODEC_OPUS {
        return None;
    }
    let bytes = &plain[12..];
    if bytes.len() > max_opus {
        return None;
    }
    Some(AudioFrame {
        slot: plain[1],
        priority: plain[2] != 0,
        epoch: u16::from_be_bytes([plain[4], plain[5]]),
        seq: u16::from_be_bytes([plain[6], plain[7]]),
        ts: u32::from_be_bytes([plain[8], plain[9], plain[10], plain[11]]),
        bytes: bytes.to_vec(),
    })
}

pub(crate) fn keepalive_payload() -> [u8; 9] {
    let mut ping = [0u8; 9];
    ping[0] = PING;
    ping
}

/// Receive-side dedup window: bit 0 is `latest`, bit n is `latest - n`.
/// Callers must check `accepts` before decrypting and `commit` only after the
/// AEAD open succeeded, exactly like the Server's Replay.
#[derive(Default)]
pub(crate) struct Replay {
    latest: Option<u64>,
    seen: [u64; 4],
}

impl Replay {
    pub(crate) fn accepts(&self, nonce: u64) -> bool {
        match self.latest {
            None => true,
            Some(last) if nonce > last => true,
            Some(last) => {
                let delta = last - nonce;
                delta < REPLAY_WINDOW && self.seen[(delta / 64) as usize] & (1 << (delta % 64)) == 0
            }
        }
    }

    pub(crate) fn commit(&mut self, nonce: u64) {
        match self.latest {
            None => {
                self.latest = Some(nonce);
                self.seen = [1, 0, 0, 0];
            }
            Some(last) if nonce > last => {
                self.seen = shift_seen(&self.seen, nonce - last);
                self.seen[0] |= 1;
                self.latest = Some(nonce);
            }
            Some(last) => {
                let delta = last - nonce;
                if delta < REPLAY_WINDOW {
                    self.seen[(delta / 64) as usize] |= 1 << (delta % 64);
                }
            }
        }
    }
}

fn shift_seen(seen: &[u64; 4], delta: u64) -> [u64; 4] {
    if delta >= REPLAY_WINDOW {
        return [0; 4];
    }
    let words = (delta / 64) as usize;
    let bits = (delta % 64) as u32;
    let mut out = [0u64; 4];
    for index in (words..4).rev() {
        let source = index - words;
        out[index] = seen[source] << bits;
        if bits > 0 && source > 0 {
            out[index] |= seen[source - 1] >> (64 - bits);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_is_yc_version_two_kind_and_uuid() {
        let id = [7u8; 16];
        for kind in [AUTH, 1, AUDIO, PING, PONG, 5] {
            let encoded = header(&id, kind);
            assert_eq!(&encoded[..4], &[b'Y', b'C', VERSION, kind]);
            assert_eq!(&encoded[4..], &id);
            assert_eq!(parse_header(&encoded), Some((kind, &id)));
        }
        assert!(parse_header(&header(&id, 0)[..19]).is_none());
        let mut wrong_version = header(&id, 2);
        wrong_version[2] = 1;
        assert!(parse_header(&wrong_version).is_none());
    }

    #[test]
    fn replay_window_accepts_255_and_rejects_256_duplicates_and_keeps_reordering() {
        let mut replay = Replay::default();
        replay.commit(1000);
        assert!(replay.accepts(999));
        replay.commit(999);
        assert!(!replay.accepts(999));
        assert!(replay.accepts(745));
        assert!(!replay.accepts(744));
        replay.commit(745);
        assert!(!replay.accepts(745));
        assert!(replay.accepts(998));
        replay.commit(998);
        assert!(!replay.accepts(998));
    }

    #[test]
    fn replay_window_resets_after_jump_past_256() {
        let mut replay = Replay::default();
        replay.commit(10);
        replay.commit(310);
        assert!(replay.accepts(55));
        assert!(!replay.accepts(54));
    }

    #[test]
    fn upstream_audio_is_type_codec_sequence_timestamp_and_payload() {
        let packet = encode_audio(7, 960, &[0xf8, 0xff]);
        assert_eq!(
            packet,
            vec![AUDIO, CODEC_OPUS, 0, 7, 0, 0, 3, 0xc0, 0xf8, 0xff]
        );
    }

    #[test]
    fn downlink_audio_decodes_every_field_and_rejects_bad_codec_or_oversize() {
        let frame = decode_downlink(
            &[
                AUDIO, 9, 1, CODEC_OPUS, 0, 5, 0, 7, 0, 0, 3, 0xc0, 0xf8, 0xff,
            ],
            960,
        )
        .unwrap();
        assert_eq!(frame.slot, 9);
        assert!(frame.priority);
        assert_eq!(frame.epoch, 5);
        assert_eq!(frame.seq, 7);
        assert_eq!(frame.ts, 960);
        assert_eq!(frame.bytes, vec![0xf8, 0xff]);

        assert!(decode_downlink(&[AUDIO, 9, 1, 1, 0, 5, 0, 7, 0, 0, 3, 0xc0, 0], 960).is_none());
        let mut oversize = vec![AUDIO, 9, 0, CODEC_OPUS, 0, 5, 0, 7, 0, 0, 0, 0];
        oversize.extend_from_slice(&vec![0u8; 961]);
        assert!(decode_downlink(&oversize, 960).is_none());
        assert!(decode_downlink(&[PONG, 0, 0, 0, 0, 0, 0, 0, 0], 960).is_none());
    }
}
