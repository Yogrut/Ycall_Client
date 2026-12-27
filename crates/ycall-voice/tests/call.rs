//! End-to-end VoiceCall test against the real `feat/tls-server` server using
//! the in-memory [`FakeAudio`] device — no sound card needed, so it runs on
//! Linux too.
//!
//! Ignored by default. Build the server, point YCALL_SERVER_BIN at its exe:
//!   cargo test -p ycall-voice --test call -- --ignored --nocapture
//!
//! Client A is a real `VoiceCall` (FakeAudio captures a 440 Hz tone at 20 ms
//! pace; playback frames are recorded). Client B is a raw
//! `Connection + VoiceSession` peer, like `tests/codec_loopback.rs`, so it can
//! assert exactly what A sends and inject packets towards A.

use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket as StdUdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as ProcCommand, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use ycall_core::{
    Bookmark, ChannelKind, Command as CoreCommand, Connection, Identity, KeyProtection,
    ReconnectPolicy, Status, bookmark_options, platform,
};
use ycall_voice::{
    AudioFrame, CallAudio, CallConfig, CallPhase, FRAME_SAMPLES, FakeAudio, JitterBuffer,
    JitterPacket, VoiceCall, VoiceDecoder, VoiceEncoder, VoiceSession,
};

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

#[derive(Clone, Default)]
struct ServerOptions {
    extra_origins: Vec<String>,
    public_ip: Option<String>,
    media_port: Option<u16>,
}

struct Server {
    child: Child,
    tcp_port: u16,
    media_port: u16,
    directory: PathBuf,
    options: ServerOptions,
    binary: PathBuf,
}
impl Server {
    /// Kill and respawn the server with the same ports/database.
    fn restart(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.child = spawn_server(
            &self.binary,
            self.tcp_port,
            self.media_port,
            &self.directory,
            &self.options,
        );
        wait_server(self.tcp_port);
    }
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
fn spawn_server(
    binary: &Path,
    tcp_port: u16,
    media_port: u16,
    directory: &Path,
    options: &ServerOptions,
) -> Child {
    let mut allowed = vec![
        format!("https://127.0.0.1:{tcp_port}"),
        "https://127.0.0.1:5173".to_owned(),
    ];
    allowed.extend(options.extra_origins.iter().cloned());
    let mut origins = vec![format!("https://127.0.0.1:{tcp_port}")];
    origins.extend(options.extra_origins.iter().cloned());
    let mut command = ProcCommand::new(binary);
    command
        .env("YCALL_BIND", format!("127.0.0.1:{tcp_port}"))
        .env("YCALL_DATABASE", directory.join("ycall.sqlite3"))
        .env("YCALL_ALLOWED_ORIGINS", allowed.join(","))
        .env("YCALL_SERVER_ORIGINS", origins.join(","))
        .env("YCALL_MEDIA_BIND", "127.0.0.1")
        .env("YCALL_MEDIA_PORT", media_port.to_string())
        .env("RUST_LOG", "ycall_server=error")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(public_ip) = &options.public_ip {
        command.env("YCALL_PUBLIC_IP", public_ip);
    }
    command.spawn().expect("spawn ycall-server")
}

fn wait_server(tcp_port: u16) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let address: SocketAddr = format!("127.0.0.1:{tcp_port}").parse().unwrap();
    loop {
        if TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok() {
            return;
        }
        assert!(Instant::now() < deadline, "server did not start listening");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[allow(clippy::zombie_processes)]
fn start_server() -> Server {
    start_server_with(ServerOptions::default())
}

fn start_server_with(options: ServerOptions) -> Server {
    let binary: PathBuf = std::env::var("YCALL_SERVER_BIN")
        .expect("YCALL_SERVER_BIN must point to a built feat/tls-server ycall-server executable")
        .into();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory: PathBuf = std::env::temp_dir().join(format!("ycall-call-server-{nanos}"));
    std::fs::create_dir_all(&directory).unwrap();
    let tcp_port = free_tcp_port();
    let media_port = options.media_port.unwrap_or_else(free_udp_port);
    let child = spawn_server(&binary, tcp_port, media_port, &directory, &options);
    wait_server(tcp_port);
    Server {
        child,
        tcp_port,
        media_port,
        directory,
        options,
        binary,
    }
}

/// Minimal TCP relay used to simulate a clean control-connection loss.
struct ControlRelay {
    port: u16,
    blocked: tokio::sync::watch::Sender<bool>,
    _task: tokio::task::JoinHandle<()>,
}
impl ControlRelay {
    fn set_blocked(&self, blocked: bool) {
        let _ = self.blocked.send(blocked);
    }
}
impl Drop for ControlRelay {
    fn drop(&mut self) {
        self._task.abort();
    }
}

async fn start_control_relay(port: u16, target: SocketAddr) -> ControlRelay {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    let (blocked, rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                break;
            };
            let mut rx = rx.clone();
            if *rx.borrow() {
                drop(client);
                continue;
            }
            tokio::spawn(async move {
                let Ok(mut upstream) = tokio::net::TcpStream::connect(target).await else {
                    return;
                };
                let mut client = client;
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut client, &mut upstream) => {}
                    _ = async {
                        loop {
                            if rx.changed().await.is_err() || *rx.borrow() {
                                break;
                            }
                        }
                    } => {}
                }
            });
        }
    });
    ControlRelay {
        port,
        blocked,
        _task: task,
    }
}

/// Loopback UDP relay: client → `relay_addr` → server UDP port. Dropping
/// datagrams here breaks media without touching the control WebSocket.
struct UdpRelay {
    blocked: Arc<AtomicBool>,
    _task: tokio::task::JoinHandle<()>,
}
impl UdpRelay {
    fn set_blocked(&self, blocked: bool) {
        self.blocked.store(blocked, Ordering::Relaxed);
    }
}
impl Drop for UdpRelay {
    fn drop(&mut self) {
        self._task.abort();
    }
}

async fn start_udp_relay(relay_addr: SocketAddr, server_addr: SocketAddr) -> UdpRelay {
    let socket = tokio::net::UdpSocket::bind(relay_addr).await.unwrap();
    let blocked = Arc::new(AtomicBool::new(false));
    let blocked_task = blocked.clone();
    let task = tokio::spawn(async move {
        let mut buffer = [0u8; 2048];
        let mut client: Option<SocketAddr> = None;
        loop {
            let Ok((len, source)) = socket.recv_from(&mut buffer).await else {
                break;
            };
            if blocked_task.load(Ordering::Relaxed) {
                continue;
            }
            if source == server_addr {
                if let Some(client) = client {
                    let _ = socket.send_to(&buffer[..len], client).await;
                }
            } else {
                client = Some(source);
                let _ = socket.send_to(&buffer[..len], server_addr).await;
            }
        }
    });
    UdpRelay {
        blocked,
        _task: task,
    }
}

/// TCP relay that can *freeze* existing connections: it stops forwarding but
/// keeps both TCP halves open, so the server never sees the old client's FIN
/// and retains the stale same-UID session. New connections are refused while
/// frozen and forwarded again after unfreeze.
struct FreezeRelay {
    port: u16,
    paused: tokio::sync::watch::Sender<bool>,
    _task: tokio::task::JoinHandle<()>,
}
impl FreezeRelay {
    fn set_paused(&self, paused: bool) {
        let _ = self.paused.send(paused);
    }
}
impl Drop for FreezeRelay {
    fn drop(&mut self) {
        self._task.abort();
    }
}

async fn start_freeze_relay(port: u16, target: SocketAddr) -> FreezeRelay {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    let (paused, rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                break;
            };
            let mut rx = rx.clone();
            if *rx.borrow() {
                // Frozen: refuse new control connections until the test reopens.
                drop(client);
                continue;
            }
            tokio::spawn(async move {
                let Ok(server) = tokio::net::TcpStream::connect(target).await else {
                    return;
                };
                let (mut client_read, mut client_write) = client.into_split();
                let (mut server_read, mut server_write) = server.into_split();
                let mut to_server = [0u8; 8192];
                let mut to_client = [0u8; 8192];
                loop {
                    tokio::select! {
                        biased;
                        changed = rx.changed() => {
                            if changed.is_err() {
                                break;
                            }
                            if *rx.borrow() {
                                // Keep all four halves alive but forward nothing.
                                // This models an old TCP connection that the
                                // server still considers open (residual session).
                                let _keep = (
                                    &mut client_read,
                                    &mut client_write,
                                    &mut server_read,
                                    &mut server_write,
                                );
                                std::future::pending::<()>().await;
                            }
                        }
                        read = client_read.read(&mut to_server) => {
                            match read {
                                Ok(0) | Err(_) => break,
                                Ok(count) => {
                                    if server_write.write_all(&to_server[..count]).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                        read = server_read.read(&mut to_client) => {
                            match read {
                                Ok(0) | Err(_) => break,
                                Ok(count) => {
                                    if client_write.write_all(&to_client[..count]).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            });
        }
    });
    FreezeRelay {
        port,
        paused,
        _task: task,
    }
}

fn fast_reconnect_policy() -> ReconnectPolicy {
    ReconnectPolicy {
        initial_delay_ms: 100,
        max_delay_ms: 300,
        total_timeout_ms: 6_000,
        jitter_percent: 0,
        control_ping_ms: 100,
        control_timeout_ms: 1_000,
        media_unstable_ms: 200,
        media_timeout_ms: 1_500,
        ..ReconnectPolicy::default()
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

async fn connect_client(
    port: u16,
    directory: PathBuf,
    nickname: &str,
) -> (Arc<Connection>, Identity) {
    connect_client_policy(port, directory, nickname, ReconnectPolicy::default()).await
}

async fn connect_client_policy(
    port: u16,
    directory: PathBuf,
    nickname: &str,
    policy: ReconnectPolicy,
) -> (Arc<Connection>, Identity) {
    std::fs::create_dir_all(&directory).unwrap();
    let identity = Identity::load(&directory, &PLAIN_PROTECTION).unwrap();
    let bookmark = Bookmark {
        address: format!("https://127.0.0.1:{port}"),
        nickname: nickname.into(),
        ..Default::default()
    };
    let mut options = bookmark_options(&bookmark, platform()).unwrap();
    // Ignored voice/reconnect integration harness: first-use TOFU confirmation
    // is exercised by the dedicated ycall-core TLS tests; here auto-confirm the
    // real feat/tls-server certificate so reconnect/voice behavior can run.
    options.trust_confirm = Some(Arc::new(|_| Ok(true)));
    let connection = Arc::new(
        Connection::start_with_policy(directory, options, &PLAIN_PROTECTION, policy).unwrap(),
    );
    wait_status(&connection, "welcome", |status| {
        status.phase == "connected" && status.snapshot.is_some()
    })
    .await;
    (connection, identity)
}

/// A 20 ms, 440 Hz, amplitude 0.25 tone frame (48 kHz mono i16).
fn tone_frame(index: u64) -> [i16; FRAME_SAMPLES] {
    let mut frame = [0i16; FRAME_SAMPLES];
    for (i, slot) in frame.iter_mut().enumerate() {
        let sample = index * FRAME_SAMPLES as u64 + i as u64;
        let t = sample as f64 / 48_000.0;
        *slot = (0.25 * (2.0 * std::f64::consts::PI * 440.0 * t).sin() * 32767.0) as i16;
    }
    frame
}

async fn wait_muted_quiet(session: &VoiceSession) -> bool {
    // After mute, swallow in-flight packets until the peer has been quiet for
    // 300 ms (or fail after 2.5 s of continuous packets).
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(300), session.recv()).await {
            Ok(Ok(_frame)) => continue,
            Ok(Err(error)) => panic!("B recv: {error}"),
            Err(_) => return true,
        }
    }
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs YCALL_SERVER_BIN pointing at a built feat/tls-server server; uses FakeAudio (no sound card)"]
async fn voice_call_audio_mute_deafen_and_stop_over_real_server() {
    let server = start_server();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("ycall-call-clients-{nanos}"));
    let (conn_a, identity_a) = connect_client(server.tcp_port, base.join("a"), "alice").await;
    let (conn_b, identity_b) = connect_client(server.tcp_port, base.join("b"), "bob").await;

    let welcome_a = wait_status(&conn_a, "welcome a", |s| s.snapshot.is_some()).await;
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
    for (conn, who) in [(&conn_a, "a"), (&conn_b, "b")] {
        let status = wait_status(conn, who, |s| s.snapshot.is_some()).await;
        if status.channel_id() != voice_channel {
            conn.send(CoreCommand::Join {
                channel: voice_channel.clone(),
                password: String::new(),
            })
            .unwrap();
        }
        wait_status(conn, "join", |s| s.channel_id() == voice_channel).await;
    }
    let status_a = wait_status(&conn_a, "joined a", |s| s.channel_id() == voice_channel).await;
    let server_id = status_a.server_id.clone();
    assert!(!server_id.is_empty());
    let slot_a = status_a
        .snapshot
        .as_ref()
        .unwrap()
        .members
        .iter()
        .find(|member| member.uid == identity_a.uid)
        .expect("alice in snapshot")
        .slot;

    // Both request a native voice endpoint. VoiceCall on the A side watches
    // the Connection's voice_endpoint event. B is a raw peer.
    conn_a
        .send(CoreCommand::Voice {
            request: "call-a".into(),
        })
        .unwrap();
    conn_b
        .send(CoreCommand::Voice {
            request: "call-b".into(),
        })
        .unwrap();

    let fake_a = FakeAudio::new();
    let fake_for_call = fake_a.clone();
    let call = VoiceCall::start(
        conn_a.clone(),
        identity_a,
        CallConfig::default(),
        move || Ok::<FakeAudio, String>(fake_for_call.clone()),
    )
    .expect("VoiceCall::start");
    call.wait_live(Duration::from_secs(20))
        .expect("VoiceCall became live");
    assert_eq!(call.phase(), CallPhase::Live);

    // B completes its own handshake after A is live, then opens receive.
    let endpoint_b = wait_status(&conn_b, "endpoint b", |s| s.voice_endpoint.is_some())
        .await
        .voice_endpoint
        .unwrap();
    let session_b = VoiceSession::connect(&endpoint_b, &identity_b, &server_id)
        .await
        .expect("voice handshake b");
    conn_b
        .send(CoreCommand::Controls {
            request: "ctl-b".into(),
            send: true,
            receive: true,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Feed A's fake microphone at 20 ms pace so VoiceCall encodes & sends.
    let feeder_fake = fake_a.clone();
    let feeder_stop = Arc::new(AtomicBool::new(false));
    let feeder_stop_thread = feeder_stop.clone();
    let feeder = std::thread::Builder::new()
        .name("call-test-feeder".into())
        .spawn(move || {
            let mut index = 0u64;
            while !feeder_stop_thread.load(Ordering::Relaxed) {
                feeder_fake.push_capture(tone_frame(index));
                index += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
        })
        .unwrap();

    // ---- B receives A's uplink audio. -------------------------------------
    let mut from_a = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while from_a.len() < 30 && Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(500), session_b.recv()).await {
            Ok(Ok(frame)) => from_a.push(frame),
            Ok(Err(error)) => panic!("B recv: {error}"),
            Err(_) => {}
        }
    }
    assert!(
        from_a.len() >= 30,
        "B should receive A's audio, got {} frames",
        from_a.len()
    );
    for frame in &from_a {
        assert_eq!(frame.slot, slot_a as u8, "server should stamp A's slot");
    }
    let mut decoder = VoiceDecoder::new().unwrap();
    let decoded_ok = from_a
        .iter()
        .take(5)
        .filter_map(|frame| decoder.decode(Some(&frame.bytes)).ok())
        .count();
    assert!(decoded_ok >= 1, "A's Opus packets should decode");
    let a_stats = call.stats();
    assert!(a_stats.sent_frames >= 20, "A should have sent frames");
    assert_eq!(a_stats.capture_dropped_frames, 0);
    // P2/P6: the 1 s Opus payload-kbps metric must populate and stay under
    // the FEC average cap; --no-fec uses the same meter.
    let payload_deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let payload_bps = call.stats().encoded_payload_bps;
        if payload_bps > 0 {
            assert!(
                payload_bps <= 40_000,
                "1s Opus payload rate exceeded 40 kbps cap: {payload_bps} bps"
            );
            break;
        }
        assert!(
            Instant::now() < payload_deadline,
            "1s Opus payload kbps metric never populated"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // ---- B sends a synthetic stream to A; A receives/mixes/plays. --------
    let mut encoder_b = VoiceEncoder::new().unwrap();
    let mut seq_b: u16 = 0;
    for _ in 0..50u16 {
        let packet = encoder_b.encode(&tone_frame(u64::from(seq_b))).unwrap();
        session_b
            .send_audio(seq_b, u32::from(seq_b) * 960, &packet)
            .await
            .unwrap();
        seq_b = seq_b.wrapping_add(1);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stats = call.stats();
    assert!(
        stats.recv_frames >= 30,
        "A should have received B's frames, got {}",
        stats.recv_frames
    );
    let target = stats
        .jitter_target_delay_ms
        .expect("A should have a live speaker with a jitter target");
    assert!(target >= 60, "unexpected jitter target {target} ms");
    assert!(
        stats.jitter_buffered_packets_max >= 1,
        "jitter buffer max should be tracked"
    );
    assert_eq!(stats.underruns, 0, "fake audio must not underrun");
    let played = fake_a.playback_frames();
    assert!(!played.is_empty(), "ticker should have produced frames");
    assert!(
        played
            .iter()
            .any(|frame| frame.iter().any(|&sample| sample != 0)),
        "A should have decoded & played B's audio"
    );

    // ---- mute: no A packets; session, keepalive, receive still alive. -----
    call.set_muted(true);
    assert!(call.is_muted());
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        wait_muted_quiet(&session_b).await,
        "B still received A's audio after mute"
    );
    let muted = call.stats();
    assert_eq!(muted.phase, CallPhase::Live, "mute must keep the call live");
    assert!(
        muted.muted_skipped_frames > 0,
        "muted capture frames should be drained and counted"
    );
    // Receive still works while muted: B sends a few frames, A counts them.
    let recv_before = call.stats().recv_frames;
    for _ in 0..12u16 {
        let packet = encoder_b.encode(&tone_frame(u64::from(seq_b))).unwrap();
        session_b
            .send_audio(seq_b, u32::from(seq_b) * 960, &packet)
            .await
            .unwrap();
        seq_b = seq_b.wrapping_add(1);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        call.stats().recv_frames > recv_before,
        "A must keep receiving while muted"
    );
    let connected = wait_status(&conn_a, "alive while muted", |s| s.phase == "connected").await;
    assert_eq!(
        connected.phase, "connected",
        "control connection stays alive"
    );
    assert_eq!(call.phase(), CallPhase::Live);

    // ---- unmute: A sends again. -------------------------------------------
    call.set_muted(false);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut resumed = 0usize;
    while resumed < 10 && Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(800), session_b.recv()).await {
            Ok(Ok(_frame)) => resumed += 1,
            Ok(Err(error)) => panic!("B recv after unmute: {error}"),
            Err(_) => {}
        }
    }
    assert!(
        resumed >= 10,
        "A should send again after unmute, got {resumed}"
    );
    assert!(call.stats().sent_frames > a_stats.sent_frames);

    // ---- deafen: receive/mixer keep running, playback emits silence. ------
    let before_deaf = call.stats();
    call.set_deafened(true);
    assert!(call.is_deafened());
    let playback_before = fake_a.playback_len();
    for _ in 0..15u16 {
        let packet = encoder_b.encode(&tone_frame(u64::from(seq_b))).unwrap();
        session_b
            .send_audio(seq_b, u32::from(seq_b) * 960, &packet)
            .await
            .unwrap();
        seq_b = seq_b.wrapping_add(1);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let deaf = call.stats();
    assert!(
        deaf.recv_frames > before_deaf.recv_frames,
        "receive continues while deafened"
    );
    assert!(
        deaf.deafened_output_frames > before_deaf.deafened_output_frames,
        "ticker should have written silence frames while deafened"
    );
    assert_eq!(deaf.underruns, 0, "deafen must not cause underruns");
    let frames_during_deaf = fake_a.playback_frames();
    assert!(frames_during_deaf.len() > playback_before);
    let tail = &frames_during_deaf[playback_before..];
    assert!(
        tail.iter()
            .all(|frame| frame.iter().all(|&sample| sample == 0)),
        "every frame played while deafened must be silence"
    );
    call.set_deafened(false);
    tokio::time::sleep(Duration::from_millis(300)).await;

    // ---- stop: no more packets, local cleanup, control connection alive. --
    call.stop();
    assert_eq!(call.phase(), CallPhase::Stopped);
    assert!(
        wait_muted_quiet(&session_b).await,
        "B still received A's audio after VoiceCall::stop"
    );
    let alive = wait_status(&conn_a, "still connected after stop", |s| {
        s.phase == "connected"
    })
    .await;
    assert_eq!(alive.phase, "connected");
    let ticks_after_stop = fake_a.tick_count();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        fake_a.tick_count(),
        ticks_after_stop,
        "ticker must have stopped with the call"
    );

    feeder_stop.store(true, Ordering::Relaxed);
    let _ = feeder.join();
    session_b.close();
}

// ---------------------------------------------------------------------------
// 5b controls: VAD (pre-roll/hangover/new segment), PTT, stream errors,
// watchdog. All use FakeAudio (no sound card) + the real server.
// ---------------------------------------------------------------------------

struct Prepared {
    conn_a: Arc<Connection>,
    conn_b: Arc<Connection>,
    identity_a: Identity,
    identity_b: Identity,
    server_id: String,
    slot_a: u16,
    _server: Server,
}

async fn join_voice(conn: &Connection) -> String {
    let welcome = wait_status(conn, "welcome", |s| s.snapshot.is_some()).await;
    let channel = welcome
        .snapshot
        .as_ref()
        .unwrap()
        .channels
        .iter()
        .find(|channel| channel.kind == ChannelKind::Voice)
        .expect("a voice channel")
        .id
        .clone();
    if welcome.channel_id() != channel {
        conn.send(CoreCommand::Join {
            channel: channel.clone(),
            password: String::new(),
        })
        .unwrap();
    }
    wait_status(conn, "join", |s| s.channel_id() == channel).await;
    channel
}

async fn prepare_two_clients() -> Prepared {
    let server = start_server();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("ycall-call-controls-{nanos}"));
    let (conn_a, identity_a) = connect_client(server.tcp_port, base.join("a"), "alice").await;
    let (conn_b, identity_b) = connect_client(server.tcp_port, base.join("b"), "bob").await;
    let channel = join_voice(&conn_a).await;
    assert_eq!(join_voice(&conn_b).await, channel);
    let status_a = wait_status(&conn_a, "joined a", |s| s.channel_id() == channel).await;
    let server_id = status_a.server_id.clone();
    assert!(!server_id.is_empty());
    let slot_a = status_a
        .snapshot
        .as_ref()
        .unwrap()
        .members
        .iter()
        .find(|member| member.uid == identity_a.uid)
        .expect("alice in snapshot")
        .slot;
    conn_a
        .send(CoreCommand::Voice {
            request: "call-a".into(),
        })
        .unwrap();
    conn_b
        .send(CoreCommand::Voice {
            request: "call-b".into(),
        })
        .unwrap();
    Prepared {
        conn_a,
        conn_b,
        identity_a,
        identity_b,
        server_id,
        slot_a,
        _server: server,
    }
}

/// Attach the raw peer B: handshake, controls receive on. Returns its session.
async fn attach_raw_peer_b(
    conn_b: &Arc<Connection>,
    identity_b: &Identity,
    server_id: &str,
) -> VoiceSession {
    let endpoint = wait_status(conn_b, "endpoint b", |s| s.voice_endpoint.is_some())
        .await
        .voice_endpoint
        .unwrap();
    let session = VoiceSession::connect(&endpoint, identity_b, server_id)
        .await
        .expect("voice handshake b");
    conn_b
        .send(CoreCommand::Controls {
            request: "ctl-b".into(),
            send: true,
            receive: true,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    session
}

/// Low-volume 440 Hz frame (amplitude 20 → RMS ≈ 14, below the 60 threshold).
fn quiet_tone(index: u64) -> [i16; FRAME_SAMPLES] {
    let mut frame = [0i16; FRAME_SAMPLES];
    for (i, slot) in frame.iter_mut().enumerate() {
        let sample = index * FRAME_SAMPLES as u64 + i as u64;
        let t = sample as f64 / 48_000.0;
        *slot = (20.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()).round() as i16;
    }
    frame
}

fn rms_of(frame: &[i16; FRAME_SAMPLES]) -> f64 {
    let sum: f64 = frame
        .iter()
        .map(|&sample| {
            let value = f64::from(sample);
            value * value
        })
        .sum();
    (sum / FRAME_SAMPLES as f64).sqrt()
}

async fn recv_frames(session: &VoiceSession, count: usize, timeout: Duration) -> Vec<AudioFrame> {
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    while out.len() < count {
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            break;
        }
        match tokio::time::timeout(remain.min(Duration::from_millis(500)), session.recv()).await {
            Ok(Ok(frame)) => out.push(frame),
            Ok(Err(error)) => panic!("B recv: {error}"),
            Err(_) => {}
        }
    }
    out
}

async fn push_frame(fake: &FakeAudio, frame: [i16; FRAME_SAMPLES]) {
    fake.push_capture(frame);
    tokio::time::sleep(Duration::from_millis(20)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs YCALL_SERVER_BIN pointing at a built feat/tls-server server; uses FakeAudio (no sound card)"]
async fn vad_pre_roll_hangover_and_new_speech_segment_over_real_server() {
    let p = prepare_two_clients().await;
    let fake = FakeAudio::new();
    let fake_for_call = fake.clone();
    let call = VoiceCall::start(
        p.conn_a.clone(),
        p.identity_a,
        CallConfig::default(),
        move || Ok::<FakeAudio, String>(fake_for_call.clone()),
    )
    .expect("VoiceCall::start");
    call.wait_live(Duration::from_secs(20)).unwrap();
    let session_b = attach_raw_peer_b(&p.conn_b, &p.identity_b, &p.server_id).await;

    // 20 quiet frames (indices 0..=19): VAD closed, nothing is sent.
    for index in 0..20u64 {
        push_frame(&fake, quiet_tone(index)).await;
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(500), session_b.recv())
            .await
            .is_err(),
        "VAD must not send packets while the input is quiet"
    );
    let quiet_stats = call.stats();
    assert_eq!(quiet_stats.sent_frames, 0, "no packet for silent frames");
    assert!(quiet_stats.capture_frames >= 20);
    assert!(quiet_stats.vad_suppressed_frames >= 15);
    assert_eq!(quiet_stats.pre_roll_flushed_frames, 0);

    // First loud frame (index 20) opens the gate: pre-roll 17,18,19 then 20.
    push_frame(&fake, tone_frame(20)).await;
    let onset = recv_frames(&session_b, 4, Duration::from_secs(2)).await;
    assert_eq!(
        onset.iter().map(|f| f.seq).collect::<Vec<_>>(),
        vec![17, 18, 19, 20],
        "pre-roll frames then the current frame, contiguous seq"
    );
    assert!(onset.iter().all(|f| f.slot == p.slot_a as u8));
    let mut decoder = VoiceDecoder::new().unwrap();
    let decoded: Vec<[i16; FRAME_SAMPLES]> = onset
        .iter()
        .map(|f| decoder.decode(Some(&f.bytes)).unwrap())
        .collect();
    let first_rms = rms_of(&decoded[0]);
    let last_rms = rms_of(&decoded[3]);
    assert!(
        first_rms < 400.0,
        "first packet should be the low-volume pre-roll frame, rms {first_rms}"
    );
    assert!(
        last_rms > 1500.0,
        "fourth packet should be the loud speech frame, rms {last_rms}"
    );
    assert_eq!(call.stats().pre_roll_flushed_frames, 3);

    // 10 more loud frames (21..=30): sent one per frame, seq contiguous.
    for index in 21..=30u64 {
        push_frame(&fake, tone_frame(index)).await;
    }
    let more = recv_frames(&session_b, 10, Duration::from_secs(2)).await;
    assert_eq!(
        more.iter().map(|f| f.seq).collect::<Vec<_>>(),
        (21..=30).collect::<Vec<_>>()
    );

    // 25 quiet frames (31..=55): 15 hangover frames still go out (31..=45).
    for index in 31..=55u64 {
        push_frame(&fake, quiet_tone(index)).await;
    }
    let tail = recv_frames(&session_b, 15, Duration::from_secs(2)).await;
    assert_eq!(
        tail.iter().map(|f| f.seq).collect::<Vec<_>>(),
        (31..=45).collect::<Vec<_>>(),
        "15 hangover frames after the last loud frame"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(600), session_b.recv())
            .await
            .is_err(),
        "no packets after the hangover expired"
    );

    // 30 more quiet frames (56..=85, 600 ms) → silence gap; then loud 86.
    // The last three quiet frames (83,84,85) are the pre-roll of the resume.
    for index in 56..=85u64 {
        push_frame(&fake, quiet_tone(index)).await;
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(250), session_b.recv())
            .await
            .is_err(),
        "still silent before the resume"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    push_frame(&fake, tone_frame(86)).await;
    let resumed = recv_frames(&session_b, 4, Duration::from_secs(2)).await;
    assert_eq!(
        resumed.iter().map(|f| f.seq).collect::<Vec<_>>(),
        vec![83, 84, 85, 86],
        "resume flushes the last 3 quiet frames then the loud frame"
    );
    let mut decoder2 = VoiceDecoder::new().unwrap();
    let resumed_decoded: Vec<[i16; FRAME_SAMPLES]> = resumed
        .iter()
        .map(|f| decoder2.decode(Some(&f.bytes)).unwrap())
        .collect();
    assert!(rms_of(&resumed_decoded[0]) < 400.0);
    assert!(rms_of(&resumed_decoded[3]) > 1500.0);
    let final_stats = call.stats();
    assert!(final_stats.pre_roll_flushed_frames >= 6);
    assert_eq!(final_stats.capture_dropped_frames, 0);
    assert_eq!(final_stats.underruns, 0);

    // Receiver side: feed the received packets into a JitterBuffer with their
    // nominal 20 ms arrival spacing, then a >500 ms arrival gap before the
    // resumed pre-roll packet (seq 83). The receiver must treat the resume as
    // a NEW SPEECH SEGMENT (gap_reset_ms = 500).
    let base = Instant::now();
    let mut jitter = JitterBuffer::new();
    let push_at = |jitter: &mut JitterBuffer, frame: &AudioFrame, arrival_ms: u64| {
        jitter.push(
            JitterPacket {
                seq: frame.seq,
                epoch: frame.epoch,
                ts: frame.ts,
                opus: frame.bytes.clone(),
            },
            base + Duration::from_millis(arrival_ms),
        );
    };
    for frame in onset.iter().chain(more.iter()).chain(tail.iter()) {
        let arrival_ms = u64::from(frame.seq - 17) * 20; // 17→0 … 45→560
        push_at(&mut jitter, frame, arrival_ms);
    }
    assert_eq!(
        jitter.stats().new_segments,
        0,
        "one continuous speech segment so far"
    );
    for frame in &resumed {
        // 700 ms arrival gap after seq 45 (560 ms), then 20 ms spacing.
        let arrival_ms = 560 + 700 + u64::from(frame.seq - 83) * 20;
        push_at(&mut jitter, frame, arrival_ms);
    }
    assert!(
        jitter.stats().new_segments >= 1,
        "a resume after >500 ms must start a new speech segment"
    );
    assert_eq!(jitter.stats().late, 0);

    call.stop();
    session_b.close();
}

async fn start_single_reconnect_call(
    port: u16,
    policy: ReconnectPolicy,
) -> (Arc<Connection>, VoiceCall, FakeAudio) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory = std::env::temp_dir().join(format!("ycall-reconnect-{nanos}"));
    let (connection, identity) = connect_client_policy(port, directory, "alice", policy).await;
    let _channel = join_voice(&connection).await;
    connection
        .send(CoreCommand::Voice {
            request: "call-reconnect".into(),
        })
        .unwrap();
    let fake = FakeAudio::new();
    let fake_for_call = fake.clone();
    let call = VoiceCall::start(
        connection.clone(),
        identity,
        CallConfig {
            reconnect: policy,
            // These reconnect tests do not feed a continuous fake microphone;
            // keep the device-stall watchdog out of the short protocol test.
            device_stall_timeout: Duration::from_secs(30),
            device_stall_grace: Duration::from_secs(30),
            ..CallConfig::default()
        },
        move || Ok::<FakeAudio, String>(fake_for_call.clone()),
    )
    .expect("VoiceCall::start");
    call.wait_live(Duration::from_secs(20))
        .expect("initial VoiceCall Live");
    (connection, call, fake)
}

async fn wait_for_call_phase(
    call: &VoiceCall,
    what: &str,
    timeout: Duration,
    predicate: impl Fn(CallPhase) -> bool,
) -> CallPhase {
    let deadline = Instant::now() + timeout;
    loop {
        let phase = call.phase();
        if predicate(phase) {
            return phase;
        }
        assert!(
            !matches!(phase, CallPhase::Failed | CallPhase::Stopped),
            "{what}: call ended early: {:?}",
            call.last_error()
        );
        assert!(
            Instant::now() < deadline,
            "{what}: timeout waiting for phase, current={phase:?}, stats={:?}",
            call.stats()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_fresh_rtt(call: &VoiceCall, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if call.stats().rtt.is_some_and(|rtt| rtt.is_fresh()) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "RTT did not become fresh after reconnect: {:?}",
            call.stats().rtt
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs YCALL_SERVER_BIN pointing at a built server; uses FakeAudio; C1 reconnect"]
async fn server_restart_reconnects_call_over_real_server() {
    let mut server = start_server();
    let mut policy = fast_reconnect_policy();
    // This is a UDP-only outage; keep the control keepalive timeout well above
    // the 1.5 s media timeout so parallel test CPU load cannot turn it into a
    // control reconnect.
    policy.control_timeout_ms = 3_000;
    let (connection, call, _fake) = start_single_reconnect_call(server.tcp_port, policy).await;
    let before = wait_status(&connection, "initial status", |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    let generation_before = before.generation;
    assert_eq!(generation_before, 1);

    server.restart();
    // Recovery can be so fast that a 20 ms poll misses Reconnecting; wait for
    // the observable recovery counter instead.
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let stats = call.stats();
        if stats.phase == CallPhase::Live && stats.reconnect_successes >= 1 {
            break;
        }
        assert!(
            !matches!(stats.phase, CallPhase::Failed | CallPhase::Stopped),
            "server restart ended call: {:?}",
            call.last_error()
        );
        assert!(
            Instant::now() < deadline,
            "server restart did not reconnect: {stats:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let after = wait_status(&connection, "control reconnected", |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert!(
        after.generation > generation_before,
        "control generation must advance on server restart"
    );
    wait_for_fresh_rtt(&call, Duration::from_secs(5)).await;
    let stats = call.stats();
    assert_eq!(stats.phase, CallPhase::Live);
    assert!(stats.reconnect_successes >= 1, "{stats:?}");
    assert!(stats.media_rehandshakes >= 1, "{stats:?}");
    assert!(stats.reconnect_attempts >= 1, "{stats:?}");
    assert!(stats.reconnect.is_none(), "{stats:?}");
    assert!(call.last_error().is_none(), "{:?}", call.last_error());
    call.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs YCALL_SERVER_BIN pointing at a built server; uses FakeAudio; C1 reconnect"]
async fn clean_control_drop_reconnects_call_over_real_server() {
    let relay_port = free_tcp_port();
    let server = start_server_with(ServerOptions {
        extra_origins: vec![format!("https://127.0.0.1:{relay_port}")],
        ..ServerOptions::default()
    });
    let relay = start_control_relay(
        relay_port,
        format!("127.0.0.1:{}", server.tcp_port).parse().unwrap(),
    )
    .await;
    let policy = fast_reconnect_policy();
    let (connection, call, _fake) = start_single_reconnect_call(relay.port, policy).await;
    let before = wait_status(&connection, "relay status", |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    let generation_before = before.generation;

    relay.set_blocked(true);
    wait_for_call_phase(
        &call,
        "clean drop reconnect",
        Duration::from_secs(3),
        |phase| phase == CallPhase::Reconnecting,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    relay.set_blocked(false);
    wait_for_call_phase(
        &call,
        "clean drop recovered",
        Duration::from_secs(10),
        |phase| phase == CallPhase::Live,
    )
    .await;
    let after = wait_status(&connection, "relay reconnected", |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert!(after.generation > generation_before);
    wait_for_fresh_rtt(&call, Duration::from_secs(5)).await;
    let stats = call.stats();
    assert_eq!(stats.phase, CallPhase::Live);
    assert!(stats.reconnect_successes >= 1, "{stats:?}");
    assert!(stats.media_rehandshakes >= 1, "{stats:?}");
    assert!(stats.reconnect.is_none(), "{stats:?}");
    assert!(call.last_error().is_none(), "{:?}", call.last_error());
    call.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs YCALL_SERVER_BIN pointing at a built server; uses FakeAudio; C1 reconnect"]
async fn udp_only_outage_rebuilds_media_without_control_reconnect() {
    let media_port = free_udp_port();
    let server = start_server_with(ServerOptions {
        public_ip: Some("127.0.0.2".into()),
        media_port: Some(media_port),
        ..ServerOptions::default()
    });
    let relay_addr: SocketAddr = format!("127.0.0.2:{media_port}").parse().unwrap();
    let server_media: SocketAddr = format!("127.0.0.1:{media_port}").parse().unwrap();
    let relay = start_udp_relay(relay_addr, server_media).await;
    let policy = fast_reconnect_policy();
    let (connection, call, _fake) = start_single_reconnect_call(server.tcp_port, policy).await;
    let before = wait_status(&connection, "udp relay status", |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    let generation_before = before.generation;

    relay.set_blocked(true);
    let mut saw_unstable = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    let reason = loop {
        let stats = call.stats();
        if stats.phase == CallPhase::Live && stats.downlink_silence_ms >= policy.media_unstable_ms {
            saw_unstable = true;
        }
        if stats.phase == CallPhase::Reconnecting {
            break stats
                .reconnect
                .as_ref()
                .map(|info| info.reason.clone())
                .unwrap_or_default();
        }
        assert!(
            !matches!(stats.phase, CallPhase::Failed | CallPhase::Stopped),
            "UDP-only outage ended call: {:?}",
            call.last_error()
        );
        assert!(
            Instant::now() < deadline,
            "UDP-only outage did not trigger media reconnect: {stats:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(
        saw_unstable,
        "3 s warning state was not observed (test threshold 200 ms)"
    );
    assert!(
        reason.contains("UDP"),
        "unexpected reconnect reason: {reason:?}"
    );

    relay.set_blocked(false);
    wait_for_call_phase(
        &call,
        "UDP-only recovered",
        Duration::from_secs(8),
        |phase| phase == CallPhase::Live,
    )
    .await;
    let after = wait_status(&connection, "udp relay still connected", |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(
        after.generation, generation_before,
        "UDP-only outage must not reconnect the control WebSocket"
    );
    wait_for_fresh_rtt(&call, Duration::from_secs(5)).await;
    let stats = call.stats();
    assert_eq!(stats.phase, CallPhase::Live);
    assert!(stats.reconnect_successes >= 1, "{stats:?}");
    assert!(stats.media_rehandshakes >= 1, "{stats:?}");
    assert!(stats.reconnect.is_none(), "{stats:?}");
    assert!(call.last_error().is_none(), "{:?}", call.last_error());
    call.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs YCALL_SERVER_BIN pointing at a built server; uses FakeAudio; C1 reconnect"]
async fn reconnect_gives_up_after_short_budget() {
    let relay_port = free_tcp_port();
    let server = start_server_with(ServerOptions {
        extra_origins: vec![format!("https://127.0.0.1:{relay_port}")],
        ..ServerOptions::default()
    });
    let relay = start_control_relay(
        relay_port,
        format!("127.0.0.1:{}", server.tcp_port).parse().unwrap(),
    )
    .await;
    let policy = ReconnectPolicy {
        total_timeout_ms: 600,
        initial_delay_ms: 100,
        max_delay_ms: 200,
        jitter_percent: 0,
        control_ping_ms: 100,
        control_timeout_ms: 400,
        media_unstable_ms: 200,
        media_timeout_ms: 800,
        ..ReconnectPolicy::default()
    };
    let (connection, call, _fake) = start_single_reconnect_call(relay.port, policy).await;
    relay.set_blocked(true);
    wait_for_call_phase(&call, "budget reclaim", Duration::from_secs(4), |phase| {
        phase == CallPhase::Reconnecting
    })
    .await;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if call.phase() == CallPhase::Failed {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "short reconnect budget did not give up: phase={:?} stats={:?}",
            call.phase(),
            call.stats()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let stats = call.stats();
    assert_eq!(stats.phase, CallPhase::Failed);
    assert!(stats.reconnect_giveups >= 1, "{stats:?}");
    assert!(stats.reconnect.is_none(), "{stats:?}");
    assert!(
        call.last_error()
            .as_deref()
            .is_none_or(|error| error.contains("重连")),
        "unexpected give-up error: {:?}",
        call.last_error()
    );
    relay.set_blocked(false);
    let _ = connection;
    call.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs S2 YCALL_SERVER_BIN; proves C2 reconnect takeover while the stale control socket stays open"]
async fn raw_connection_takeover_skips_initial_controls() {
    let relay_port = free_tcp_port();
    let server = start_server_with(ServerOptions {
        extra_origins: vec![format!("https://127.0.0.1:{relay_port}")],
        ..ServerOptions::default()
    });
    let relay = start_freeze_relay(
        relay_port,
        format!("127.0.0.1:{}", server.tcp_port).parse().unwrap(),
    )
    .await;
    let policy = fast_reconnect_policy();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory = std::env::temp_dir().join(format!("ycall-takeover-raw-{nanos}"));
    let (connection, identity) =
        connect_client_policy(relay.port, directory, "alice", policy).await;
    connection
        .send(CoreCommand::Controls {
            request: "controls-on".into(),
            send: true,
            receive: true,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut enabled = false;
    while Instant::now() < deadline {
        if let Some(status) = connection.status_since(0)
            && status.phase == "connected"
            && let Some(snapshot) = &status.snapshot
            && let Some(member) = snapshot.members.iter().find(|m| m.uid == identity.uid)
            && !member.input_muted
            && !member.output_muted
        {
            enabled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        enabled,
        "Controls send/receive=true must be observable first"
    );
    let generation_before = connection.status_since(0).unwrap().generation;

    relay.set_paused(true);
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        if let Some(status) = connection.status_since(0) {
            if status.phase == "reconnecting" {
                break;
            }
            assert!(
                status.phase != "disconnected",
                "connection gave up on frozen socket: {}",
                status.message
            );
        }
        assert!(
            Instant::now() < deadline,
            "control keepalive did not detect the frozen socket"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The relay keeps the old server-side TCP open, so the server still has
    // the stale session until Auth.reconnect takes it over.
    tokio::time::sleep(Duration::from_millis(250)).await;
    relay.set_paused(false);
    let deadline = Instant::now() + Duration::from_secs(10);
    let generation_after = loop {
        if let Some(status) = connection.status_since(0) {
            if status.phase == "disconnected" {
                panic!("takeover reconnect failed: {}", status.message);
            }
            if status.phase == "connected" && status.generation > generation_before {
                break status.generation;
            }
        }
        assert!(
            Instant::now() < deadline,
            "takeover did not complete while old control socket stayed open"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    // If C2 mistakenly sent initial Controls{false,false} after the takeover,
    // the server would clear the inherited send/receive flags and snapshot it.
    tokio::time::sleep(Duration::from_millis(350)).await;
    let status = connection.status_since(0).unwrap();
    assert_eq!(status.generation, generation_after);
    let snapshot = status.snapshot.as_ref().expect("takeover snapshot");
    let member = snapshot
        .members
        .iter()
        .find(|member| member.uid == identity.uid)
        .expect("own member after takeover");
    assert!(
        !member.input_muted,
        "C2 takeover must inherit send=true and skip initial Controls{{false,false}}"
    );
    assert!(
        !member.output_muted,
        "C2 takeover must inherit receive=true and skip initial Controls{{false,false}}"
    );
    drop(connection);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs S2 YCALL_SERVER_BIN; C2 VoiceCall takeover while the stale control socket remains open"]
async fn reconnect_takeover_recovers_while_old_control_socket_remains_open() {
    let relay_port = free_tcp_port();
    let server = start_server_with(ServerOptions {
        extra_origins: vec![format!("https://127.0.0.1:{relay_port}")],
        ..ServerOptions::default()
    });
    let relay = start_freeze_relay(
        relay_port,
        format!("127.0.0.1:{}", server.tcp_port).parse().unwrap(),
    )
    .await;
    let policy = fast_reconnect_policy();
    let (connection, call, _fake) = start_single_reconnect_call(relay.port, policy).await;
    let before = wait_status(&connection, "pre-freeze status", |status| {
        status.phase == "connected" && status.snapshot.is_some()
    })
    .await;
    let generation_before = before.generation;

    relay.set_paused(true);
    wait_for_call_phase(
        &call,
        "takeover reconnect",
        Duration::from_secs(4),
        |phase| phase == CallPhase::Reconnecting,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    relay.set_paused(false);
    wait_for_call_phase(
        &call,
        "takeover recovered",
        Duration::from_secs(10),
        |phase| phase == CallPhase::Live,
    )
    .await;
    let after = wait_status(&connection, "takeover connected", |status| {
        status.phase == "connected" && status.snapshot.is_some()
    })
    .await;
    assert!(
        after.generation > generation_before,
        "takeover must establish a new control generation"
    );
    wait_for_fresh_rtt(&call, Duration::from_secs(5)).await;
    let stats = call.stats();
    assert_eq!(stats.phase, CallPhase::Live);
    assert!(stats.reconnect_successes >= 1, "{stats:?}");
    assert!(stats.media_rehandshakes >= 1, "{stats:?}");
    assert!(stats.reconnect.is_none(), "{stats:?}");
    assert!(
        stats.reconnect_total_ms < 6_000,
        "takeover should not wait for the server's 30 s read timeout: {stats:?}"
    );
    assert!(call.last_error().is_none(), "{:?}", call.last_error());
    call.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs YCALL_SERVER_BIN pointing at a built feat/tls-server server; uses FakeAudio (no sound card)"]
async fn dump_arrivals_records_trace_before_a_dropping_recv_queue_over_real_server() {
    let p = prepare_two_clients().await;
    let dir = std::env::temp_dir().join(format!(
        "ycall-arrivals-it-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("trace.arrivals.csv");
    let fake = FakeAudio::new();
    let fake_for_call = fake.clone();
    // Capacity 1: a short burst from B must overflow the receive queue.
    let config = CallConfig {
        recv_queue_frames: 1,
        dump_arrivals: Some(path.clone()),
        ..CallConfig::default()
    };
    let call = VoiceCall::start(p.conn_a.clone(), p.identity_a, config, move || {
        Ok::<FakeAudio, String>(fake_for_call.clone())
    })
    .expect("VoiceCall::start");
    call.wait_live(Duration::from_secs(20)).unwrap();
    let session_b = attach_raw_peer_b(&p.conn_b, &p.identity_b, &p.server_id).await;

    let mut encoder_b = VoiceEncoder::new().unwrap();
    for seq in 0..25u16 {
        let packet = encoder_b.encode(&tone_frame(u64::from(seq))).unwrap();
        session_b
            .send_audio(seq, u32::from(seq) * 960, &packet)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    // Let the receive task drain and the writer thread flush.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let stats = call.stats();
    call.stop();
    session_b.close();

    assert!(
        stats.recv_queue_dropped > 0,
        "capacity 1 + 25 packets at 1 ms spacing must overflow the recv queue: {stats:?}"
    );
    assert_eq!(
        stats.dump_arrivals_frames, stats.recv_frames,
        "every received frame must have a trace row, even when the recv queue dropped it"
    );
    assert_eq!(stats.dump_arrivals_dropped, 0);
    assert_eq!(stats.dump_arrivals_errors, 0);
    let text = std::fs::read_to_string(&path).unwrap();
    let trace = ycall_voice::replay::parse_arrivals_csv(&text).expect("trace parses");
    assert_eq!(trace.rows.len() as u64, stats.recv_frames);
    assert!(trace.rows.len() >= 16, "rows: {}", trace.rows.len());
    assert!(
        trace
            .rows
            .windows(2)
            .all(|pair| pair[0].arrival_us <= pair[1].arrival_us)
    );
    assert!(
        trace.rows.windows(2).all(|pair| pair[0].seq < pair[1].seq),
        "arrival order should follow B's send order"
    );
    assert!(trace.rows.iter().all(|row| !row.payload.is_empty()));
    // Payload bytes survive the CSV round-trip and decode with the real decoder.
    let mut decoder = VoiceDecoder::new().unwrap();
    let pcm = decoder
        .decode(Some(&trace.rows[0].payload))
        .expect("first trace payload must be a valid Opus packet");
    assert_eq!(pcm.len(), FRAME_SAMPLES);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs YCALL_SERVER_BIN pointing at a built feat/tls-server server; uses FakeAudio (no sound card)"]
async fn ptt_only_sends_while_pressed_with_release_hold_over_real_server() {
    let p = prepare_two_clients().await;
    let fake = FakeAudio::new();
    let fake_for_call = fake.clone();
    let config = CallConfig {
        ptt_mode: true,
        ptt_release_delay_ms: 100,
        ..CallConfig::default()
    };
    let call = VoiceCall::start(p.conn_a.clone(), p.identity_a, config, move || {
        Ok::<FakeAudio, String>(fake_for_call.clone())
    })
    .expect("VoiceCall::start");
    call.wait_live(Duration::from_secs(20)).unwrap();
    assert!(call.is_ptt_mode());
    assert!(!call.is_ptt_pressed());
    let session_b = attach_raw_peer_b(&p.conn_b, &p.identity_b, &p.server_id).await;

    // Released: 5 quiet frames are buffered, not sent.
    for index in 0..5u64 {
        push_frame(&fake, quiet_tone(index)).await;
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(400), session_b.recv())
            .await
            .is_err(),
        "PTT released must not send"
    );
    assert_eq!(call.stats().sent_frames, 0);
    assert!(call.stats().ptt_released_frames >= 4);

    // Press: pre-roll 2,3,4 then current 5 (PTT bypasses VAD; quiet is sent).
    call.set_ptt(true);
    assert!(call.is_ptt_pressed());
    push_frame(&fake, quiet_tone(5)).await;
    let pressed = recv_frames(&session_b, 4, Duration::from_secs(2)).await;
    assert_eq!(
        pressed.iter().map(|f| f.seq).collect::<Vec<_>>(),
        vec![2, 3, 4, 5]
    );
    for index in 6..=7u64 {
        push_frame(&fake, quiet_tone(index)).await;
    }
    let more = recv_frames(&session_b, 2, Duration::from_secs(2)).await;
    assert_eq!(
        more.iter().map(|f| f.seq).collect::<Vec<_>>(),
        vec![6, 7],
        "while pressed, every frame is sent"
    );

    // Release: 5 more frames (100 ms) are still sent, then it stops.
    call.set_ptt(false);
    for index in 8..=14u64 {
        push_frame(&fake, quiet_tone(index)).await;
    }
    let hold = recv_frames(&session_b, 5, Duration::from_secs(2)).await;
    assert_eq!(
        hold.iter().map(|f| f.seq).collect::<Vec<_>>(),
        vec![8, 9, 10, 11, 12],
        "100 ms release hold = 5 frames"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(400), session_b.recv())
            .await
            .is_err(),
        "no packets after the release hold"
    );
    assert_eq!(call.stats().sent_frames, 4 + 2 + 5);

    // Mute wins over PTT: pressed + muted sends nothing.
    call.set_ptt(true);
    call.set_muted(true);
    push_frame(&fake, quiet_tone(15)).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(400), session_b.recv())
            .await
            .is_err(),
        "mute must override PTT"
    );
    call.set_muted(false);
    push_frame(&fake, quiet_tone(16)).await;
    let after_mute = recv_frames(&session_b, 4, Duration::from_secs(2)).await;
    assert_eq!(
        after_mute.iter().map(|f| f.seq).collect::<Vec<_>>(),
        vec![13, 14, 15, 16],
        "unmute flushes the buffered pre-roll then the current frame"
    );

    call.stop();
    session_b.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs YCALL_SERVER_BIN pointing at a built feat/tls-server server; uses FakeAudio (no sound card)"]
async fn stream_errors_fail_the_call_with_reason_but_xrun_is_benign() {
    let p = prepare_two_clients().await;
    let fake = FakeAudio::new();
    let fake_for_call = fake.clone();
    let call = VoiceCall::start(
        p.conn_a.clone(),
        p.identity_a,
        CallConfig::default(),
        move || Ok::<FakeAudio, String>(fake_for_call.clone()),
    )
    .expect("VoiceCall::start");
    call.wait_live(Duration::from_secs(20)).unwrap();

    // A startup-style Xrun is benign: the call stays Live.
    fake.simulate_stream_error("输入", "Xrun", None);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(call.phase(), CallPhase::Live, "Xrun must not fail the call");
    let stats = call.stats();
    assert_eq!(stats.stream_errors, 1);
    assert_eq!(stats.stream_errors_xrun, 1);
    assert_eq!(stats.stream_errors_device_changed, 0);
    assert_eq!(stats.stream_errors_other, 0);
    let events = fake.stream_error_events();
    assert_eq!(events.len(), 1);
    assert!(
        events[0].wall_unix_ms > 1_700_000_000_000,
        "simulated error must carry a wall-clock UTC timestamp"
    );
    assert_eq!(events[0].kind, "Xrun");

    // DeviceChanged is also benign and counted separately.
    fake.simulate_stream_error("输出", "DeviceChanged", None);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(call.phase(), CallPhase::Live);
    let stats = call.stats();
    assert_eq!(stats.stream_errors, 2);
    assert_eq!(stats.stream_errors_xrun, 1);
    assert_eq!(stats.stream_errors_device_changed, 1);
    assert_eq!(stats.stream_errors_other, 0);
    assert_eq!(fake.stream_error_events().len(), 2);

    // A fatal stream error (device removed) fails the call with the reason.
    fake.simulate_stream_error("输出", "DeviceNotAvailable", Some("headset removed"));
    let deadline = Instant::now() + Duration::from_secs(3);
    while call.phase() != CallPhase::Failed {
        assert!(
            Instant::now() < deadline,
            "expected Failed, still {:?}",
            call.phase()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let error = call.last_error().expect("failure reason");
    assert!(
        error.contains("输出"),
        "reason should name the stream: {error}"
    );
    assert!(
        error.contains("DeviceNotAvailable"),
        "reason should name the cpal kind: {error}"
    );
    assert!(
        error.contains("headset removed"),
        "reason should carry cpal's description: {error}"
    );
    let stats = call.stats();
    assert_eq!(
        stats.stream_errors, 3,
        "counters must be current on failure"
    );
    assert_eq!(stats.stream_errors_xrun, 1);
    assert_eq!(stats.stream_errors_device_changed, 1);
    assert_eq!(stats.stream_errors_other, 1);
    // The ticker must have stopped with the failed call.
    let ticks = fake.tick_count();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fake.tick_count(), ticks, "ticker must stop after failure");
    call.stop();
    assert_eq!(call.phase(), CallPhase::Stopped);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs YCALL_SERVER_BIN pointing at a built feat/tls-server server; uses FakeAudio (no sound card)"]
async fn watchdog_fails_a_stalled_output_after_the_startup_grace() {
    let p = prepare_two_clients().await;
    let fake = FakeAudio::new();
    let fake_for_call = fake.clone();
    let config = CallConfig {
        device_stall_grace: Duration::from_millis(200),
        device_stall_timeout: Duration::from_millis(250),
        ..CallConfig::default()
    };
    let call = VoiceCall::start(p.conn_a.clone(), p.identity_a, config, move || {
        Ok::<FakeAudio, String>(fake_for_call.clone())
    })
    .expect("VoiceCall::start");
    call.wait_live(Duration::from_secs(20)).unwrap();

    // Keep the capture side flowing so only the output stream stalls.
    let feeder_fake = fake.clone();
    let feeder_stop = Arc::new(AtomicBool::new(false));
    let feeder_stop_thread = feeder_stop.clone();
    let feeder = std::thread::Builder::new()
        .name("watchdog-feeder".into())
        .spawn(move || {
            let mut index = 0u64;
            while !feeder_stop_thread.load(Ordering::Relaxed) {
                feeder_fake.push_capture(tone_frame(index));
                index += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(call.phase(), CallPhase::Live);

    // Output callbacks stop (device unplugged/stalled); the input keeps going.
    fake.set_output_stalled(true);
    let deadline = Instant::now() + Duration::from_secs(3);
    while call.phase() != CallPhase::Failed {
        assert!(
            Instant::now() < deadline,
            "expected output-stall failure, still {:?}",
            call.phase()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let error = call.last_error().expect("watchdog reason");
    assert!(error.contains("输出流"), "reason: {error}");
    assert!(error.contains("没有回调"), "reason: {error}");
    feeder_stop.store(true, Ordering::Relaxed);
    let _ = feeder.join();
    call.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs YCALL_SERVER_BIN pointing at a built feat/tls-server server; uses FakeAudio (no sound card)"]
async fn watchdog_fails_a_stalled_input_after_the_startup_grace() {
    let p = prepare_two_clients().await;
    let fake = FakeAudio::new();
    let fake_for_call = fake.clone();
    let config = CallConfig {
        device_stall_grace: Duration::from_millis(200),
        device_stall_timeout: Duration::from_millis(250),
        ..CallConfig::default()
    };
    let call = VoiceCall::start(p.conn_a.clone(), p.identity_a, config, move || {
        Ok::<FakeAudio, String>(fake_for_call.clone())
    })
    .expect("VoiceCall::start");
    call.wait_live(Duration::from_secs(20)).unwrap();

    // Feed capture for a while (past the grace period), then stop feeding:
    // the fake input "callback" counter freezes while the output ticks on.
    for index in 0..15u64 {
        push_frame(&fake, tone_frame(index)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let deadline = Instant::now() + Duration::from_secs(3);
    while call.phase() != CallPhase::Failed {
        assert!(
            Instant::now() < deadline,
            "expected input-stall failure, still {:?}",
            call.phase()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let error = call.last_error().expect("watchdog reason");
    assert!(error.contains("输入流"), "reason: {error}");
    assert!(error.contains("没有回调"), "reason: {error}");
    call.stop();
}

// ---------------------------------------------------------------------------
// 5c diagnostics: --dump-sent / --dump-mix WAV dumps
// ---------------------------------------------------------------------------

fn read_wav_samples(path: &std::path::Path) -> Vec<i16> {
    let bytes = std::fs::read(path).expect("read wav");
    assert!(bytes.len() >= 44, "wav too short: {}", bytes.len());
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    assert_eq!(&bytes[12..16], b"fmt ");
    assert_eq!(&bytes[36..40], b"data");
    let data_len = u32::from_le_bytes(bytes[40..44].try_into().unwrap()) as usize;
    assert_eq!(data_len, bytes.len() - 44, "data chunk size");
    assert_eq!(u16::from_le_bytes([bytes[22], bytes[23]]), 1, "mono");
    assert_eq!(
        u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
        48_000
    );
    assert_eq!(u16::from_le_bytes([bytes[34], bytes[35]]), 16);
    bytes[44..]
        .chunks_exact(2)
        .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
        .collect()
}

fn wav_frame(samples: &[i16], frame: usize) -> &[i16] {
    &samples[frame * FRAME_SAMPLES..(frame + 1) * FRAME_SAMPLES]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs YCALL_SERVER_BIN pointing at a built feat/tls-server server; uses FakeAudio (no sound card)"]
async fn dump_sent_and_mix_wavs_over_real_server() {
    let p = prepare_two_clients().await;
    let fake = FakeAudio::new();
    let fake_for_call = fake.clone();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("ycall-dump-it-{stamp}"));
    std::fs::create_dir_all(&dir).unwrap();
    let sent_path = dir.join("sent.wav");
    let mix_path = dir.join("mix.wav");
    let config = CallConfig {
        dump_sent: Some(sent_path.clone()),
        dump_mix: Some(mix_path.clone()),
        ..CallConfig::default()
    };
    let call = VoiceCall::start(p.conn_a.clone(), p.identity_a, config, move || {
        Ok::<FakeAudio, String>(fake_for_call.clone())
    })
    .expect("VoiceCall::start");
    call.wait_live(Duration::from_secs(20)).unwrap();
    let session_b = attach_raw_peer_b(&p.conn_b, &p.identity_b, &p.server_id).await;

    // Capture schedule: 0..=19 quiet, 20..=25 loud, 26..=45 quiet.
    for index in 0..20u64 {
        push_frame(&fake, quiet_tone(index)).await;
    }
    for index in 20..=25u64 {
        push_frame(&fake, tone_frame(index)).await;
    }
    for index in 26..=45u64 {
        push_frame(&fake, quiet_tone(index)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    // B -> A audio so the mix dump contains real PCM, not only silence.
    let mut encoder_b = VoiceEncoder::new().unwrap();
    for seq in 0..12u16 {
        let packet = encoder_b.encode(&tone_frame(u64::from(seq))).unwrap();
        session_b
            .send_audio(seq, u32::from(seq) * 960, &packet)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(450)).await;

    let before = call.stats();
    assert_eq!(before.capture_frames, 46, "captured frames before stop");
    assert!(before.recv_frames > 0, "B's audio should reach A");
    call.stop();
    let stats = call.stats();
    assert_eq!(stats.dump_errors, 0, "dump writer errors");
    assert_eq!(stats.dump_sent_dropped, 0);
    assert_eq!(stats.dump_mix_dropped, 0);

    // ---- sent WAV: capture-clock aligned, pre-roll included, gaps zero ----
    let sent = read_wav_samples(&sent_path);
    assert_eq!(
        sent.len(),
        46 * FRAME_SAMPLES,
        "sent WAV length must equal the captured frame count"
    );
    let all_zero = |frame: usize| wav_frame(&sent, frame).iter().all(|&s| s == 0);
    for frame in 0..17 {
        assert!(all_zero(frame), "frame {frame} should be zero-filled");
    }
    // Pre-roll: the three quiet frames before the first loud frame are dumped.
    for frame in 17..=19 {
        assert_eq!(wav_frame(&sent, frame), &quiet_tone(frame as u64));
    }
    for frame in 20..=25 {
        assert_eq!(
            wav_frame(&sent, frame),
            &tone_frame(frame as u64),
            "spoken frame {frame}"
        );
    }
    for frame in 26..=40 {
        assert_eq!(
            wav_frame(&sent, frame),
            &quiet_tone(frame as u64),
            "hangover frame {frame}"
        );
    }
    for frame in 41..46 {
        assert!(
            all_zero(frame),
            "suppressed frame {frame} should be zero-filled"
        );
    }
    assert_eq!(
        stats.dump_sent_frames, 24,
        "4 onset (3 pre-roll + current) + 5 loud + 15 hangover"
    );
    assert_eq!(stats.sent_frames, 24);

    // ---- mix WAV: frames handed to the playback ring, incl. B's audio -----
    let mix = read_wav_samples(&mix_path);
    assert_eq!(mix.len() % FRAME_SAMPLES, 0);
    assert_eq!(
        mix.len() / FRAME_SAMPLES,
        stats.dump_mix_frames as usize,
        "mix WAV frame count must match the reported tick count"
    );
    assert!(
        stats.dump_mix_frames > 30,
        "mix ticks: {}",
        stats.dump_mix_frames
    );
    let nonzero = mix.iter().filter(|&&sample| sample != 0).count();
    assert!(nonzero > 0, "mix dump should contain B's decoded audio");

    let _ = std::fs::remove_dir_all(&dir);
    session_b.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs YCALL_SERVER_BIN pointing at a built feat/tls-server server; uses FakeAudio (no sound card)"]
async fn rtt_probe_and_latency_estimate_over_real_server() {
    let p = prepare_two_clients().await;
    let fake = FakeAudio::new();
    let fake_for_call = fake.clone();
    let call = VoiceCall::start(
        p.conn_a.clone(),
        p.identity_a,
        CallConfig::default(),
        move || Ok::<FakeAudio, String>(fake_for_call.clone()),
    )
    .expect("VoiceCall::start");
    call.wait_live(Duration::from_secs(20)).unwrap();
    let session_b = attach_raw_peer_b(&p.conn_b, &p.identity_b, &p.server_id).await;

    // The supervisor sends one encrypted PING per second; the server echoes
    // the probe token in a PONG and recv() feeds the RTT tracker.
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut rtt = None;
    while Instant::now() < deadline {
        if let Some(stats) = call.stats().rtt
            && stats.samples >= 2
        {
            rtt = Some(stats);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let rtt = rtt.unwrap_or_else(|| panic!("expected >=2 RTT samples; stats={:?}", call.stats()));
    assert!(rtt.samples >= 2);
    assert!(
        rtt.last_ms.is_finite() && rtt.last_ms >= 0.0 && rtt.last_ms < 1000.0,
        "loopback RTT should be small: {rtt:?}"
    );
    assert!(rtt.min_ms <= rtt.last_ms + 1e-6, "{rtt:?}");
    assert!(rtt.min_ms <= rtt.mean_ms + 1e-6, "{rtt:?}");
    // Before any downstream audio there is no jitter target -> no estimate.
    assert!(call.stats().latency.is_none());

    // Send B's audio to A so a speaker + jitter target exist, then the
    // per-second estimate becomes Some and includes the six required terms.
    let mut encoder_b = VoiceEncoder::new().unwrap();
    for seq in 0..=12u16 {
        let packet = encoder_b.encode(&tone_frame(u64::from(seq))).unwrap();
        session_b
            .send_audio(seq, u32::from(seq) * 960, &packet)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut estimate = None;
    while Instant::now() < deadline {
        if let Some(latency) = call.stats().latency {
            estimate = Some(latency);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let estimate = estimate.expect("latency estimate after remote audio + RTT");
    assert_eq!(estimate.capture_frame_ms, 20.0);
    assert!(
        (40..=200).contains(&estimate.jitter_target_ms),
        "jitter target out of range: {estimate:?}"
    );
    assert!(
        estimate.network_one_way_ms > 0.0 && estimate.network_one_way_ms < 500.0,
        "local RTT/2 should be small on loopback: {estimate:?}"
    );
    assert!(estimate.total_ms >= estimate.jitter_target_ms as f32 + 20.0);
    // FakeAudio has no callback/ring concept: those terms are zero.
    assert_eq!(estimate.capture_callback_ms, 0.0);
    assert_eq!(estimate.output_callback_ms, 0.0);
    assert_eq!(estimate.playback_ring_ms, 0.0);
    assert_eq!(estimate.capture_resample_ms, 0.0);
    assert_eq!(estimate.output_resample_ms, 0.0);

    call.stop();
    session_b.close();
}
