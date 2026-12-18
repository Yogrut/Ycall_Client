//! End-to-end VoiceCall test against the real `feat/voice-v2` server using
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
use std::path::PathBuf;
use std::process::{Child, Command as ProcCommand, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use ycall_core::{
    Bookmark, ChannelKind, Command as CoreCommand, Connection, Identity, KeyProtection, Status,
    bookmark_options, platform,
};
use ycall_voice::{
    CallConfig, CallPhase, FRAME_SAMPLES, FakeAudio, VoiceCall, VoiceDecoder, VoiceEncoder,
    VoiceSession,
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
        .expect("YCALL_SERVER_BIN must point to a built feat/voice-v2 ycall-server executable");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory: PathBuf = std::env::temp_dir().join(format!("ycall-call-server-{nanos}"));
    std::fs::create_dir_all(&directory).unwrap();
    let tcp_port = free_tcp_port();
    let media_port = free_udp_port();
    let child = ProcCommand::new(&binary)
        .env("YCALL_BIND", format!("127.0.0.1:{tcp_port}"))
        .env("YCALL_DATABASE", directory.join("ycall.sqlite3"))
        .env(
            "YCALL_ALLOWED_ORIGINS",
            format!("http://127.0.0.1:{tcp_port},http://127.0.0.1:5173"),
        )
        .env(
            "YCALL_SERVER_ORIGINS",
            format!("http://127.0.0.1:{tcp_port}"),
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

async fn connect_client(
    port: u16,
    directory: PathBuf,
    nickname: &str,
) -> (Arc<Connection>, Identity) {
    std::fs::create_dir_all(&directory).unwrap();
    let identity = Identity::load(&directory, &PLAIN_PROTECTION).unwrap();
    let bookmark = Bookmark {
        address: format!("http://127.0.0.1:{port}"),
        nickname: nickname.into(),
        ..Default::default()
    };
    let options = bookmark_options(&bookmark, platform()).unwrap();
    let connection =
        Arc::new(Connection::start_with(directory, options, &PLAIN_PROTECTION).unwrap());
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
#[ignore = "needs YCALL_SERVER_BIN pointing at a built feat/voice-v2 server; uses FakeAudio (no sound card)"]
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
