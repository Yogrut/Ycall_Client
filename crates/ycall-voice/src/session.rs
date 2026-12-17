//! VoiceSession: Noise NK handshake over UDP and encrypted v2 AUDIO frames.
use crate::wire::{
    AUDIO, AUTH, HEADER, READY, Replay, decode_downlink, encode_audio, header, keepalive_payload,
    parse_header,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use snow::{Builder, StatelessTransportState};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};
use ycall_core::{Identity, VoiceEndpoint};

const PATTERN: &str = "Noise_NK_25519_ChaChaPoly_BLAKE2s";
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_millis(500);
const KEEPALIVE: Duration = Duration::from_secs(10);
const MAX_DATAGRAM_DEFAULT: usize = 1200;
const MAX_OPUS_DEFAULT: usize = 960;

/// One decoded downstream AUDIO frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioFrame {
    pub slot: u8,
    pub priority: bool,
    pub epoch: u16,
    pub seq: u16,
    pub ts: u32,
    pub bytes: Vec<u8>,
}

struct Cipher {
    state: StatelessTransportState,
    send_nonce: u64,
    replay: Replay,
}

impl Cipher {
    fn seal(&mut self, plaintext: &[u8], id: &[u8; 16]) -> Result<Vec<u8>, String> {
        let mut out = vec![0u8; plaintext.len() + 16];
        let nonce = self.send_nonce;
        let written = self
            .state
            .write_message(nonce, plaintext, &mut out)
            .map_err(|error| format!("语音包加密失败：{error}"))?;
        let mut packet = Vec::with_capacity(HEADER + 8 + written);
        packet.extend_from_slice(&header(id, AUDIO));
        packet.extend_from_slice(&nonce.to_be_bytes());
        packet.extend_from_slice(&out[..written]);
        self.send_nonce += 1;
        Ok(packet)
    }

    fn open(&mut self, packet: &[u8], id: &[u8; 16]) -> Result<Vec<u8>, String> {
        let Some((kind, packet_id)) = parse_header(packet) else {
            return Err("语音包头无效".into());
        };
        if kind != AUDIO || packet_id != id {
            return Err("语音包头无效".into());
        }
        if packet.len() < HEADER + 8 + 16 {
            return Err("语音包过短".into());
        }
        let nonce = u64::from_be_bytes(packet[HEADER..HEADER + 8].try_into().unwrap());
        if !self.replay.accepts(nonce) {
            return Err("重复或过期语音包".into());
        }
        let mut plain = vec![0u8; packet.len() - HEADER - 8];
        let read = self
            .state
            .read_message(nonce, &packet[HEADER + 8..], &mut plain)
            .map_err(|_| "语音包认证失败".to_string())?;
        plain.truncate(read);
        // Only a successful AEAD open advances the replay window.
        self.replay.commit(nonce);
        Ok(plain)
    }
}

/// One authenticated UDP voice session.
///
/// Callers must keep calling [`VoiceSession::recv`] and drain it regularly.
/// The Server answers every PING with a PONG; if the caller stops calling
/// `recv` (for example while only sending), those PONGs will eventually fill
/// the socket receive buffer.
pub struct VoiceSession {
    socket: Arc<UdpSocket>,
    cipher: Arc<Mutex<Cipher>>,
    id: [u8; 16],
    max_opus: usize,
    max_datagram: usize,
    keepalive: JoinHandle<()>,
    last_sent: Mutex<Option<Vec<u8>>>,
}

impl VoiceSession {
    pub async fn connect(
        endpoint: &VoiceEndpoint,
        identity: &Identity,
        server_id: &str,
    ) -> Result<Self, String> {
        if endpoint.protocol != 2 {
            return Err("服务器语音协议版本不受支持（需要 2）".into());
        }
        let voice = uuid::Uuid::parse_str(&endpoint.voice).map_err(|_| "语音会话标识无效")?;
        let id = *voice.as_bytes();
        let address: SocketAddr = endpoint.address.parse().map_err(|_| "语音端点地址无效")?;
        let server_key = STANDARD
            .decode(&endpoint.server_key)
            .map_err(|_| "服务器语音公钥无效")?;
        if server_key.len() != 32 {
            return Err("服务器语音公钥无效".into());
        }
        let max_opus = if endpoint.max_opus == 0 {
            MAX_OPUS_DEFAULT
        } else {
            endpoint.max_opus as usize
        };
        let max_datagram = if endpoint.max_datagram == 0 {
            MAX_DATAGRAM_DEFAULT
        } else {
            (endpoint.max_datagram as usize).max(64)
        };

        let socket = UdpSocket::bind(bind_address_for(address))
            .await
            .map_err(|error| format!("无法创建语音套接字：{error}"))?;
        socket
            .connect(address)
            .await
            .map_err(|error| format!("无法连接语音端点：{error}"))?;

        let prologue = format!("Ycall/native/v2/{server_id}/{}", endpoint.voice);
        let params: snow::params::NoiseParams = PATTERN
            .parse()
            .map_err(|error: snow::Error| error.to_string())?;
        let mut handshake = Builder::new(params)
            .remote_public_key(&server_key)
            .map_err(|_| "服务器语音公钥无效".to_string())?
            .prologue(prologue.as_bytes())
            .map_err(|error| error.to_string())?
            .build_initiator()
            .map_err(|error| error.to_string())?;

        let deadline = Instant::now() + HANDSHAKE_LIMIT;
        let mut buffer = vec![0u8; max_datagram.max(1200)];
        let mut scratch = vec![0u8; max_datagram.max(1200)];

        let mut hello = header(&id, 0).to_vec();
        let written = handshake
            .write_message(&[], &mut scratch)
            .map_err(|error| error.to_string())?;
        hello.extend_from_slice(&scratch[..written]);

        // Phase 1: resend the same hello every RETRY until a kind-1 response.
        let mut got_response = false;
        while Instant::now() < deadline {
            socket
                .send(&hello)
                .await
                .map_err(|error| format!("语音握手发送失败：{error}"))?;
            let wait = RETRY.min(deadline.saturating_duration_since(Instant::now()));
            if wait.is_zero() {
                break;
            }
            match timeout(wait, socket.recv(&mut buffer)).await {
                Ok(Ok(n)) => {
                    if let Some((kind, packet_id)) = parse_header(&buffer[..n])
                        && kind == 1
                        && packet_id == &id
                    {
                        let mut out = vec![0u8; max_datagram.max(1200)];
                        if let Ok(0) = handshake.read_message(&buffer[HEADER..n], &mut out) {
                            got_response = true;
                            break;
                        }
                    }
                }
                Ok(Err(error)) => return Err(format!("语音握手接收失败：{error}")),
                Err(_) => {}
            }
        }
        if !got_response {
            return Err("语音握手超时".into());
        }

        let hash = STANDARD.encode(handshake.get_handshake_hash());
        let public = STANDARD
            .decode(&identity.public)
            .map_err(|_| "身份公钥无效")?;
        let signature = STANDARD
            .decode(identity.sign_voice_handshake(
                server_id,
                hash.as_str(),
                endpoint.voice.as_str(),
            ))
            .map_err(|_| "身份签名无效")?;
        if public.len() != 65 || signature.len() != 64 {
            return Err("身份签名格式无效".into());
        }
        let mut auth = Vec::with_capacity(130);
        auth.push(AUTH);
        auth.extend_from_slice(&public);
        auth.extend_from_slice(&signature);

        let state = handshake
            .into_stateless_transport_mode()
            .map_err(|error| error.to_string())?;
        let mut cipher = Cipher {
            state,
            send_nonce: 0,
            replay: Replay::default(),
        };
        // AUTH consumes client nonce 0. Retransmit this exact ciphertext; never
        // re-encrypt, otherwise the server would see a different nonce.
        let proof = cipher.seal(&auth, &id)?;

        // Phase 2: resend the same proof packet until READY.
        let mut ready = false;
        while Instant::now() < deadline {
            socket
                .send(&proof)
                .await
                .map_err(|error| format!("语音身份证明发送失败：{error}"))?;
            let wait = RETRY.min(deadline.saturating_duration_since(Instant::now()));
            if wait.is_zero() {
                break;
            }
            match timeout(wait, socket.recv(&mut buffer)).await {
                Ok(Ok(n)) => {
                    if let Ok(plain) = cipher.open(&buffer[..n], &id)
                        && plain.first() == Some(&READY)
                    {
                        ready = true;
                        break;
                    }
                }
                Ok(Err(error)) => return Err(format!("语音握手接收失败：{error}")),
                Err(_) => {}
            }
        }
        if !ready {
            return Err("语音握手超时".into());
        }

        let socket = Arc::new(socket);
        let cipher = Arc::new(Mutex::new(cipher));
        let keepalive = tokio::spawn(keepalive_loop(socket.clone(), cipher.clone(), id));
        Ok(Self {
            socket,
            cipher,
            id,
            max_opus,
            max_datagram,
            keepalive,
            last_sent: Mutex::new(None),
        })
    }

    /// Send one upstream AUDIO: `[2, codec 0, seq u16, ts u32, bytes]`.
    pub async fn send_audio(&self, seq: u16, ts: u32, bytes: &[u8]) -> Result<(), String> {
        validate_audio_payload(bytes, self.max_opus)?;
        let packet = {
            let mut cipher = self
                .cipher
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            cipher.seal(&encode_audio(seq, ts, bytes), &self.id)?
        };
        if let Ok(mut last) = self.last_sent.lock() {
            *last = Some(packet.clone());
        }
        self.socket
            .send(&packet)
            .await
            .map_err(|error| format!("语音发送失败：{error}"))?;
        Ok(())
    }

    /// Return the next downstream AUDIO frame. PONG/READY/unknown types, bad
    /// codecs, oversize frames and unauthenticated packets are skipped.
    pub async fn recv(&self) -> Result<AudioFrame, String> {
        let mut buffer = vec![0u8; self.max_datagram.max(1200)];
        loop {
            let n = self
                .socket
                .recv(&mut buffer)
                .await
                .map_err(|error| format!("语音接收失败：{error}"))?;
            let opened = {
                let mut cipher = self
                    .cipher
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                cipher.open(&buffer[..n], &self.id)
            };
            let Ok(plain) = opened else {
                continue;
            };
            if let Some(frame) = decode_downlink(&plain, self.max_opus) {
                return Ok(frame);
            }
        }
    }

    /// 最近一个音频包：由 `send_audio` 封装的最后一段密文，供传输测试重放
    /// 真实包使用（不包含 AUTH 与保活包）。
    pub fn last_sent_packet(&self) -> Option<Vec<u8>> {
        self.last_sent.lock().ok().and_then(|last| last.clone())
    }

    pub fn close(self) {}
}

fn bind_address_for(remote: SocketAddr) -> &'static str {
    match remote {
        SocketAddr::V4(_) => "0.0.0.0:0",
        SocketAddr::V6(_) => "[::]:0",
    }
}

fn validate_audio_payload(bytes: &[u8], max_opus: usize) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("语音载荷不能为空".into());
    }
    if bytes.len() > max_opus {
        return Err("语音载荷超过服务器允许的上限".into());
    }
    Ok(())
}

impl Drop for VoiceSession {
    fn drop(&mut self) {
        self.keepalive.abort();
    }
}

async fn keepalive_loop(socket: Arc<UdpSocket>, cipher: Arc<Mutex<Cipher>>, id: [u8; 16]) {
    let mut interval = tokio::time::interval(KEEPALIVE);
    interval.tick().await;
    loop {
        interval.tick().await;
        let packet = {
            let mut cipher = cipher.lock().unwrap_or_else(|error| error.into_inner());
            cipher.seal(&keepalive_payload(), &id)
        };
        if let Ok(packet) = packet {
            let _ = socket.send(&packet).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ycall_core::KeyProtection;

    struct PlainProtection;
    impl KeyProtection for PlainProtection {
        fn seal(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
            Ok(plaintext.to_vec())
        }
        fn open(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
            Ok(ciphertext.to_vec())
        }
    }

    #[test]
    fn wrong_protocol_is_rejected_without_touching_the_network() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("ycall-voice-proto-{nanos}"));
        let identity = Identity::load(&directory, &PlainProtection).unwrap();
        let endpoint = VoiceEndpoint {
            request: "1".into(),
            voice: "00000000-0000-0000-0000-000000000001".into(),
            protocol: 1,
            address: "127.0.0.1:1".into(),
            server_key: "AAAA".into(),
            max_datagram: 1200,
            max_opus: 960,
        };
        let error = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                VoiceSession::connect(&endpoint, &identity, "server")
                    .await
                    .err()
            })
            .unwrap();
        assert_eq!(error, "服务器语音协议版本不受支持（需要 2）");
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn cipher_nonce_increments_and_round_trips_between_snow_endpoints() {
        let params: snow::params::NoiseParams = PATTERN.parse().unwrap();
        let responder_keys = Builder::new(params.clone()).generate_keypair().unwrap();
        let mut initiator = Builder::new(params.clone())
            .remote_public_key(&responder_keys.public)
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut responder = Builder::new(params)
            .local_private_key(&responder_keys.private)
            .unwrap()
            .build_responder()
            .unwrap();
        let mut buffer = [0u8; 1024];
        let mut out = [0u8; 1024];
        let n = initiator.write_message(&[], &mut buffer).unwrap();
        responder.read_message(&buffer[..n], &mut out).unwrap();
        let n = responder.write_message(&[], &mut buffer).unwrap();
        initiator.read_message(&buffer[..n], &mut out).unwrap();

        let id = [3u8; 16];
        let mut sender = Cipher {
            state: initiator.into_stateless_transport_mode().unwrap(),
            send_nonce: 0,
            replay: Replay::default(),
        };
        let mut receiver = Cipher {
            state: responder.into_stateless_transport_mode().unwrap(),
            send_nonce: 0,
            replay: Replay::default(),
        };
        for expected in 0u64..3 {
            let packet = sender.seal(b"frame", &id).unwrap();
            assert_eq!(
                u64::from_be_bytes(packet[HEADER..HEADER + 8].try_into().unwrap()),
                expected
            );
            assert_eq!(receiver.open(&packet, &id).unwrap(), b"frame");
        }
        assert_eq!(sender.send_nonce, 3);
    }

    #[test]
    fn bind_address_follows_the_endpoint_family() {
        assert_eq!(
            bind_address_for("127.0.0.1:30500".parse().unwrap()),
            "0.0.0.0:0"
        );
        assert_eq!(bind_address_for("[::1]:30500".parse().unwrap()), "[::]:0");
    }

    #[test]
    fn audio_payload_rejects_empty_and_oversize_but_accepts_the_limits() {
        assert!(validate_audio_payload(&[], 960).is_err());
        assert!(validate_audio_payload(&[0u8; 961], 960).is_err());
        assert!(validate_audio_payload(&[0u8; 960], 960).is_ok());
        assert!(validate_audio_payload(&[0u8; 1], 960).is_ok());
    }

    fn cipher_pair() -> (Cipher, Cipher) {
        let params: snow::params::NoiseParams = PATTERN.parse().unwrap();
        let responder_keys = Builder::new(params.clone()).generate_keypair().unwrap();
        let mut initiator = Builder::new(params.clone())
            .remote_public_key(&responder_keys.public)
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut responder = Builder::new(params)
            .local_private_key(&responder_keys.private)
            .unwrap()
            .build_responder()
            .unwrap();
        let mut buffer = [0u8; 1024];
        let mut out = [0u8; 1024];
        let n = initiator.write_message(&[], &mut buffer).unwrap();
        responder.read_message(&buffer[..n], &mut out).unwrap();
        let n = responder.write_message(&[], &mut buffer).unwrap();
        initiator.read_message(&buffer[..n], &mut out).unwrap();
        (
            Cipher {
                state: initiator.into_stateless_transport_mode().unwrap(),
                send_nonce: 0,
                replay: Replay::default(),
            },
            Cipher {
                state: responder.into_stateless_transport_mode().unwrap(),
                send_nonce: 0,
                replay: Replay::default(),
            },
        )
    }

    fn seal_with_nonce(sender: &mut Cipher, nonce: u64, id: &[u8; 16], payload: &[u8]) -> Vec<u8> {
        let saved = sender.send_nonce;
        sender.send_nonce = nonce;
        let packet = sender.seal(payload, id).unwrap();
        sender.send_nonce = saved;
        packet
    }

    #[test]
    fn downlink_replay_window_is_256_and_forgeries_do_not_consume_nonces() {
        let id = [11u8; 16];

        // Out of order is accepted once; duplicates are rejected.
        let (mut sender, mut receiver) = cipher_pair();
        assert!(
            receiver
                .open(&seal_with_nonce(&mut sender, 100, &id, b"a"), &id)
                .is_ok()
        );
        assert!(
            receiver
                .open(&seal_with_nonce(&mut sender, 99, &id, b"a"), &id)
                .is_ok()
        );
        assert!(
            receiver
                .open(&seal_with_nonce(&mut sender, 99, &id, b"a"), &id)
                .is_err()
        );
        assert!(
            receiver
                .open(&seal_with_nonce(&mut sender, 100, &id, b"a"), &id)
                .is_err()
        );

        // Window boundary: 255 back from the newest accepted, 256 rejected.
        let (mut sender, mut receiver) = cipher_pair();
        assert!(
            receiver
                .open(&seal_with_nonce(&mut sender, 300, &id, b"a"), &id)
                .is_ok()
        );
        assert!(
            receiver
                .open(&seal_with_nonce(&mut sender, 45, &id, b"a"), &id)
                .is_ok()
        ); // 300 - 255
        assert!(
            receiver
                .open(&seal_with_nonce(&mut sender, 45, &id, b"a"), &id)
                .is_err()
        );
        assert!(
            receiver
                .open(&seal_with_nonce(&mut sender, 44, &id, b"a"), &id)
                .is_err()
        ); // 300 - 256

        // A forged ciphertext fails and does not consume its nonce/window bit.
        let (mut sender, mut receiver) = cipher_pair();
        let mut forged = seal_with_nonce(&mut sender, 0, &id, b"audio");
        *forged.last_mut().unwrap() ^= 0xff;
        assert!(receiver.open(&forged, &id).is_err());
        assert!(
            receiver
                .open(&seal_with_nonce(&mut sender, 0, &id, b"audio"), &id)
                .is_ok()
        );
        assert!(
            receiver
                .open(&seal_with_nonce(&mut sender, 1, &id, b"audio"), &id)
                .is_ok()
        );
    }
}
