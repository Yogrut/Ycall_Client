//! End-to-end test against the real `feat/tls-server` server.
//!
//! Ignored by default. Build the server, point YCALL_SERVER_BIN at its exe and:
//!   cargo test -p ycall-voice --test transport -- --ignored --nocapture
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket as StdUdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use ycall_core::{
    Bookmark, ChannelKind, Command as CoreCommand, Connection, Identity, KeyProtection, Status,
    bookmark_options, platform,
};
use ycall_voice::VoiceSession;

/// Test-only pass-through protection: identity.dpapi holds the raw scalar.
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
    let directory: PathBuf = std::env::temp_dir().join(format!("ycall-voice-server-{nanos}"));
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
    let mut options = bookmark_options(&bookmark, platform()).unwrap();
    options.trust_confirm = Some(std::sync::Arc::new(|_| Ok(true)));
    let connection = Connection::start_with(directory, options, &PLAIN_PROTECTION).unwrap();
    wait_status(&connection, "welcome", |status| {
        status.phase == "connected" && status.snapshot.is_some()
    })
    .await;
    (connection, identity)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs YCALL_SERVER_BIN pointing at a built feat/tls-server server"]
async fn two_clients_exchange_audio_over_the_real_tls_server() {
    let server = start_server();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("ycall-voice-clients-{nanos}"));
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

    assert!(!status_a.server_id.is_empty());
    assert_eq!(status_a.server_id, status_b.server_id);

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
    // The control connection replaces every command's `request` with its own
    // incrementing id, so match on the endpoint event itself, not on our text.
    let endpoint_a = wait_status(&connection_a, "endpoint a", |s| s.voice_endpoint.is_some())
        .await
        .voice_endpoint
        .unwrap();
    let endpoint_b = wait_status(&connection_b, "endpoint b", |s| s.voice_endpoint.is_some())
        .await
        .voice_endpoint
        .unwrap();
    assert_eq!(endpoint_a.protocol, 2);
    assert_eq!(endpoint_a.max_opus, 960);

    let session_a = VoiceSession::connect(&endpoint_a, &identity_a, &status_a.server_id)
        .await
        .expect("voice handshake a");
    let session_b = VoiceSession::connect(&endpoint_b, &identity_b, &status_b.server_id)
        .await
        .expect("voice handshake b");

    // READY arrived: only now may the control session open send/receive.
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

    let slot_a = status_a
        .snapshot
        .as_ref()
        .unwrap()
        .members
        .iter()
        .find(|member| member.uid == identity_a.uid)
        .expect("alice in snapshot")
        .slot;

    let mut sent = Vec::new();
    for i in 0..100u16 {
        let payload = vec![0x5a, i as u8, (i >> 8) as u8, 0xa5];
        let seq = 1000 + i;
        let ts = 960 * u32::from(seq);
        session_a.send_audio(seq, ts, &payload).await.unwrap();
        // 20 ms pacing keeps the server's 16-packet inbox queue from dropping
        // a burst; the wire allows up to 72 KB/s per session.
        tokio::time::sleep(Duration::from_millis(5)).await;
        sent.push((seq, ts, payload));
    }

    let mut received = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    while received.len() < 100 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "received {} of 100", received.len());
        match tokio::time::timeout(remaining, session_b.recv()).await {
            Ok(Ok(frame)) => received.push(frame),
            Ok(Err(error)) => panic!("recv: {error}"),
            Err(_) => panic!("timeout: received {} of 100", received.len()),
        }
    }
    received.sort_by_key(|frame| frame.seq);
    for (frame, (seq, ts, payload)) in received.iter().zip(&sent) {
        assert_eq!(frame.slot, slot_a as u8);
        assert!(!frame.priority);
        assert_eq!(frame.seq, *seq);
        assert_eq!(frame.ts, *ts);
        assert_eq!(&frame.bytes, payload);
    }
    assert!(
        received
            .windows(2)
            .all(|pair| pair[0].epoch == pair[1].epoch)
    );

    // Forged, replayed and oversized datagrams from a third address must be
    // rejected by the server without disturbing either session.
    let raw = StdUdpSocket::bind("127.0.0.1:0").unwrap();
    let server_address: SocketAddr = endpoint_a.address.parse().unwrap();
    raw.send_to(b"not a valid ycall voice packet", server_address)
        .unwrap();
    let replay = session_a.last_sent_packet().expect("last audio packet");
    raw.send_to(&replay, server_address).unwrap();
    raw.send_to(&vec![0u8; 1300], server_address).unwrap();

    // Client-side payload limit as well.
    assert!(session_a.send_audio(9, 9, &vec![0u8; 961]).await.is_err());

    session_a
        .send_audio(2000, 1_920_000, b"after-attacks")
        .await
        .unwrap();
    let next = tokio::time::timeout(Duration::from_secs(5), session_b.recv())
        .await
        .expect("frame after attacks")
        .unwrap();
    assert_eq!(next.seq, 2000);
    assert_eq!(&next.bytes, b"after-attacks");

    // Control connections and voice sessions are still alive.
    let alive_a = wait_status(&connection_a, "alive a", |s| s.phase == "connected").await;
    let alive_b = wait_status(&connection_b, "alive b", |s| s.phase == "connected").await;
    assert!(!alive_a.server_id.is_empty());
    assert!(!alive_b.server_id.is_empty());

    session_a.close();
    session_b.close();
    drop(connection_a);
    drop(connection_b);
    drop(server);
}
