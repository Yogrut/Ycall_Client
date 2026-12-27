//! Codec loopback integration test: encode a sweep on A, relay it through the
//! real feat/tls-server server, decode on B and compare the aligned SNR.
//!
//! Ignored by default. Run with:
//!   YCALL_SERVER_BIN=<path to ycall-server.exe> cargo test -p ycall-voice --test codec_loopback -- --ignored --nocapture
use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket as StdUdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use ycall_core::{
    Bookmark, ChannelKind, Command as CoreCommand, Connection, Identity, KeyProtection, Status,
    bookmark_options,
};
use ycall_voice::{FRAME_SAMPLES, SAMPLE_RATE, VoiceDecoder, VoiceEncoder, VoiceSession};

struct PlainProtection;
impl KeyProtection for PlainProtection {
    fn seal(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        Ok(plaintext.to_vec())
    }
    fn open(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        Ok(ciphertext.to_vec())
    }
}
static PLAIN_PROTECTION: PlainProtection = PlainProtection;

struct Server {
    child: Child,
    tcp_port: u16,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_tcp_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}
fn free_udp_port() -> u16 {
    StdUdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[allow(clippy::zombie_processes)] // the Child is owned by `Server`, whose Drop kills and waits
fn start_server() -> Server {
    let binary = std::env::var("YCALL_SERVER_BIN")
        .expect("YCALL_SERVER_BIN must point to a built feat/tls-server ycall-server executable");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory: PathBuf = std::env::temp_dir().join(format!("ycall-codec-server-{nanos}"));
    std::fs::create_dir_all(&directory).unwrap();
    let tcp_port = free_tcp_port();
    let media_port = free_udp_port();
    let child = Command::new(&binary)
        .env("YCALL_BIND", format!("127.0.0.1:{tcp_port}"))
        .env("YCALL_DATABASE", directory.join("ycall.sqlite3"))
        .env(
            "YCALL_ALLOWED_ORIGINS",
            format!("https://127.0.0.1:{tcp_port},https://127.0.0.1:5173"),
        )
        .env(
            "YCALL_SERVER_ORIGINS",
            format!("https://127.0.0.1:{tcp_port}"),
        )
        .env("YCALL_MEDIA_BIND", "127.0.0.1")
        .env("YCALL_MEDIA_PORT", media_port.to_string())
        .env("RUST_LOG", "ycall_server=error")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ycall-server");
    let deadline = Instant::now() + Duration::from_secs(15);
    let address: SocketAddr = format!("127.0.0.1:{tcp_port}").parse().unwrap();
    loop {
        if TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok() {
            return Server { child, tcp_port };
        }
        assert!(Instant::now() < deadline, "server did not start listening");
        std::thread::sleep(Duration::from_millis(100));
    }
}

async fn wait_status(
    connection: &Connection,
    what: &str,
    predicate: impl Fn(&Status) -> bool,
) -> Status {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut last_message = String::new();
    loop {
        if let Some(status) = connection.status_since(0) {
            if status.phase == "disconnected" {
                panic!("{what}: disconnected: {}", status.message);
            }
            last_message = status.message.clone();
            if predicate(&status) {
                return status;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timeout waiting for {what}: {last_message}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn connect_client(port: u16, directory: PathBuf, nickname: &str) -> (Connection, Identity) {
    std::fs::create_dir_all(&directory).unwrap();
    let identity = Identity::load(&directory, &PLAIN_PROTECTION).unwrap();
    let bookmark = Bookmark {
        address: format!("https://127.0.0.1:{port}"),
        nickname: nickname.into(),
        ..Default::default()
    };
    let mut options = bookmark_options(&bookmark, &PLAIN_PROTECTION).unwrap();
    options.trust_confirm = Some(std::sync::Arc::new(|_| Ok(true)));
    let connection = Connection::start_with(directory, options, &PLAIN_PROTECTION).unwrap();
    wait_status(&connection, "welcome", |status| {
        status.phase == "connected" && status.snapshot.is_some()
    })
    .await;
    (connection, identity)
}

/// `source[t]` corresponds to `decoded[t + delay]`; positive delay = codec lag.
fn best_delay(source: &[i16], decoded: &[i16], max_delay: isize) -> isize {
    let mut best = (0isize, f64::MIN);
    for delay in -max_delay..=max_delay {
        let start = if delay < 0 { (-delay) as usize } else { 0 };
        let end = (source.len() as isize)
            .min(decoded.len() as isize - delay)
            .max(0) as usize;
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

fn snr_db(source: &[i16], decoded: &[i16], delay: isize) -> f64 {
    let start = if delay < 0 { (-delay) as usize } else { 0 };
    let end = (source.len() as isize)
        .min(decoded.len() as isize - delay)
        .max(0) as usize;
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

fn sweep(frames: usize) -> Vec<i16> {
    let mut out = Vec::with_capacity(frames * FRAME_SAMPLES);
    let mut phase = 0.0f64;
    for frame in 0..frames {
        for k in 0..FRAME_SAMPLES {
            let progress = (frame * FRAME_SAMPLES + k) as f64 / (frames * FRAME_SAMPLES) as f64;
            let hz = 220.0 + (900.0 - 220.0) * progress;
            phase += 2.0 * std::f64::consts::PI * hz / f64::from(SAMPLE_RATE);
            out.push((12_000.0 * phase.sin()).round() as i16);
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs YCALL_SERVER_BIN pointing at a built feat/tls-server server"]
async fn encoded_sweep_survives_the_real_server_and_meets_the_snr_threshold() {
    let server = start_server();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("ycall-codec-clients-{nanos}"));
    let (connection_a, identity_a) = connect_client(server.tcp_port, base.join("a"), "alice").await;
    let (connection_b, identity_b) = connect_client(server.tcp_port, base.join("b"), "bob").await;

    let welcome_a = wait_status(&connection_a, "welcome a", |s| s.snapshot.is_some()).await;
    let voice_channel = welcome_a
        .snapshot
        .as_ref()
        .unwrap()
        .channels
        .iter()
        .find(|channel| channel.kind == ChannelKind::Voice)
        .expect("a voice channel")
        .id
        .clone();
    if welcome_a.channel_id() != voice_channel {
        connection_a
            .send(CoreCommand::Join {
                channel: voice_channel.clone(),
                password: String::new(),
            })
            .unwrap();
    }
    let status_a = wait_status(&connection_a, "join a", |s| s.channel_id() == voice_channel).await;
    let welcome_b = wait_status(&connection_b, "welcome b", |s| s.snapshot.is_some()).await;
    if welcome_b.channel_id() != voice_channel {
        connection_b
            .send(CoreCommand::Join {
                channel: voice_channel.clone(),
                password: String::new(),
            })
            .unwrap();
    }
    let status_b = wait_status(&connection_b, "join b", |s| s.channel_id() == voice_channel).await;

    connection_a
        .send(CoreCommand::Voice {
            request: "voice-a".into(),
        })
        .unwrap();
    connection_b
        .send(CoreCommand::Voice {
            request: "voice-b".into(),
        })
        .unwrap();
    let endpoint_a = wait_status(&connection_a, "endpoint a", |s| s.voice_endpoint.is_some())
        .await
        .voice_endpoint
        .unwrap();
    let endpoint_b = wait_status(&connection_b, "endpoint b", |s| s.voice_endpoint.is_some())
        .await
        .voice_endpoint
        .unwrap();

    let session_a = VoiceSession::connect(&endpoint_a, &identity_a, &status_a.server_id)
        .await
        .expect("voice handshake a");
    let session_b = VoiceSession::connect(&endpoint_b, &identity_b, &status_b.server_id)
        .await
        .expect("voice handshake b");
    connection_a
        .send(CoreCommand::Controls {
            request: "ctl-a".into(),
            send: true,
            receive: true,
        })
        .unwrap();
    connection_b
        .send(CoreCommand::Controls {
            request: "ctl-b".into(),
            send: true,
            receive: true,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let frames = 60usize;
    let source = sweep(frames);
    let mut encoder = VoiceEncoder::new().unwrap();
    let mut packets = Vec::with_capacity(frames);
    for chunk in source.chunks_exact(FRAME_SAMPLES) {
        packets.push(encoder.encode(chunk.try_into().unwrap()).unwrap());
    }
    assert!(packets.iter().all(|p| !p.is_empty() && p.len() <= 960));

    let sender = tokio::spawn(async move {
        for (index, packet) in packets.iter().enumerate() {
            session_a
                .send_audio(index as u16, index as u32 * FRAME_SAMPLES as u32, packet)
                .await?;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok::<(), String>(())
    });

    let mut received: HashMap<u16, Vec<u8>> = HashMap::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while received.len() < frames {
        assert!(
            Instant::now() < deadline,
            "received {} of {frames}",
            received.len()
        );
        match tokio::time::timeout(Duration::from_millis(200), session_b.recv()).await {
            Ok(Ok(frame)) => {
                if (frame.seq as usize) < frames {
                    received.insert(frame.seq, frame.bytes);
                }
            }
            Ok(Err(error)) => panic!("recv: {error}"),
            Err(_) => {}
        }
    }
    sender.await.unwrap().unwrap();

    let mut decoder = VoiceDecoder::new().unwrap();
    let mut decoded = Vec::with_capacity(frames * FRAME_SAMPLES);
    for seq in 0..frames as u16 {
        match received.get(&seq) {
            Some(bytes) => decoded.extend_from_slice(&decoder.decode(Some(bytes)).unwrap()),
            None => decoded.extend_from_slice(&decoder.decode(None).unwrap()),
        }
    }
    let delay = best_delay(&source, &decoded, 1_500);
    let snr = snr_db(&source, &decoded, delay);
    eprintln!("codec loopback SNR = {snr:.2} dB (delay {delay} samples)");

    // Measured on Windows with opus-codec 0.2.0 / libopus 1.5.2: 15.09 dB.
    // Threshold = measured minus ~3 dB (12.0) so another machine has margin.
    assert!(snr > 12.0, "codec loopback SNR too low: {snr:.2} dB");
}
