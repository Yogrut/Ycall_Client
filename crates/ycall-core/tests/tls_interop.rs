//! Real interop against the `feat/tls-server` `ycall-server` binary and a
//! throwaway database/identity. No deployment or real server is contacted.
//! If `YCALL_SERVER_BIN` is set it must point at that binary; otherwise the
//! sibling `Ycall_Server/target/debug/ycall-server(.exe)` build is used when
//! present, and the test skips with a message when no build exists.

use std::collections::BTreeMap;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use ycall_core::tls::{self, TrustPrompt};
use ycall_core::{
    Bookmark, Connection, ConnectionEvent, Identity, IdentityChangeKind, KeyProtection,
    ReconnectPolicy, Status, TrustPromptKind, bookmark_options, platform,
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
static PLAIN: PlainProtection = PlainProtection;

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "ycall-tls-interop-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn server_binary() -> Option<PathBuf> {
    if let Some(value) = std::env::var_os("YCALL_SERVER_BIN") {
        let path = PathBuf::from(value);
        assert!(
            path.is_file(),
            "YCALL_SERVER_BIN does not point to a built feat/tls-server ycall-server executable"
        );
        return Some(path);
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let name = if cfg!(windows) {
        "ycall-server.exe"
    } else {
        "ycall-server"
    };
    let sibling = manifest
        .join("../../../Ycall_Server/target/debug")
        .join(name);
    sibling.is_file().then_some(sibling)
}

fn free_tcp_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}
fn free_udp_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Server {
    binary: PathBuf,
    database: PathBuf,
    tls_port: u16,
    media_port: u16,
    child: Option<Child>,
}

impl Server {
    fn start(binary: &Path, directory: &Path, tls_port: u16, media_port: u16) -> Self {
        let database = directory.join("ycall.sqlite3");
        let mut server = Self {
            binary: binary.to_owned(),
            database,
            tls_port,
            media_port,
            child: None,
        };
        server.spawn();
        server
    }

    fn start_fresh(binary: &Path, directory: &Path) -> Self {
        Self::start(binary, directory, free_tcp_port(), free_udp_port())
    }

    fn spawn(&mut self) {
        let mut command = Command::new(&self.binary);
        command
            .env("YCALL_BIND", format!("127.0.0.1:{}", self.tls_port))
            .env("YCALL_DATABASE", &self.database)
            .env(
                "YCALL_ALLOWED_ORIGINS",
                format!("https://127.0.0.1:{},https://localhost:5173", self.tls_port),
            )
            .env(
                "YCALL_SERVER_ORIGINS",
                format!("https://127.0.0.1:{}", self.tls_port),
            )
            .env("YCALL_MEDIA_BIND", "127.0.0.1")
            .env("YCALL_MEDIA_PORT", self.media_port.to_string())
            .env("YCALL_STATS_INTERVAL_MS", "0")
            .env("RUST_LOG", "ycall_server=error")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = command.spawn().expect("spawn feat/tls-server ycall-server");
        self.child = Some(child);
        self.wait_ready();
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let address: std::net::SocketAddr = format!("127.0.0.1:{}", self.tls_port).parse().unwrap();
        loop {
            let cert_ready = self.cert_info().is_ok();
            let listening =
                TcpStream::connect_timeout(&address, Duration::from_millis(150)).is_ok();
            if cert_ready && listening {
                return;
            }
            if let Some(child) = self.child.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                panic!("feat/tls-server server exited before ready: {status}");
            }
            assert!(
                Instant::now() < deadline,
                "feat/tls-server server did not become ready"
            );
            std::thread::sleep(Duration::from_millis(80));
        }
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn cert_info(&self) -> Result<tls::CertInfo, String> {
        let pem = std::fs::read_to_string(format!("{}.tls/server.crt", self.database.display()))
            .map_err(|error| error.to_string())?;
        tls::certificate_info_from_pem(&pem)
    }

    /// Stop, optionally destroy the persisted TLS identity, then start again on
    /// the same database/ports. Removing `.tls` forces a fresh key + cert while
    /// the server UUID (in the database) stays unchanged.
    fn restart(&mut self, rotate_identity: bool) {
        self.stop();
        if rotate_identity {
            std::fs::remove_dir_all(format!("{}.tls", self.database.display())).unwrap();
        }
        self.spawn();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

fn fast_policy() -> ReconnectPolicy {
    ReconnectPolicy {
        initial_delay_ms: 100,
        max_delay_ms: 300,
        total_timeout_ms: 8_000,
        jitter_percent: 0,
        control_ping_ms: 100,
        control_timeout_ms: 1_000,
        media_unstable_ms: 200,
        media_timeout_ms: 1_500,
        ..ReconnectPolicy::default()
    }
}

fn bookmark(address: &str) -> Bookmark {
    Bookmark {
        address: address.into(),
        nickname: "tls-interop".into(),
        ..Bookmark::default()
    }
}

fn client_options(_directory: &Path, tls_port: u16) -> ycall_core::Options {
    let bookmark = bookmark(&format!("https://127.0.0.1:{tls_port}"));
    bookmark_options(&bookmark, platform()).unwrap()
}

async fn wait_status(
    connection: &Connection,
    timeout: Duration,
    predicate: impl Fn(&Status) -> bool,
) -> Status {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = connection.status_since(0)
            && (predicate(&status) || status.phase == "disconnected")
        {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "timeout waiting for connection status"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_event(
    events: &mut tokio::sync::broadcast::Receiver<ConnectionEvent>,
    timeout: Duration,
) -> ConnectionEvent {
    tokio::time::timeout(timeout, events.recv())
        .await
        .expect("timed out waiting for connection event")
        .expect("connection event channel closed")
}

fn read_origin_pins(dir: &Path) -> BTreeMap<String, String> {
    serde_json::from_slice(&std::fs::read(dir.join("server-pins.json")).unwrap()).unwrap()
}

#[tokio::test]
async fn real_strict_new_server_prompt_decline_confirm_reconnect_byte_preservation() {
    let Some(binary) = server_binary() else {
        eprintln!(
            "skipping real TLS interop: YCALL_SERVER_BIN not set and sibling server build absent"
        );
        return;
    };
    let server_temp = TempDir::new("server");
    let mut server = Server::start_fresh(&binary, server_temp.path());
    let expected = server.cert_info().unwrap();

    let temp = TempDir::new("tofu");
    let dir = temp.path().join("client");
    std::fs::create_dir_all(&dir).unwrap();
    // Pre-existing frozen files: settings and identity must stay byte-identical;
    // server-pins gets ONLY the expected new HTTPS origin entry (old HTTP entry
    // is retained, never upgraded/reused).
    let settings_bytes = br#"{"bookmarks":[],"unknown":123}"#.to_vec();
    std::fs::write(dir.join("settings.json"), &settings_bytes).unwrap();
    let _identity = Identity::load(&dir, &PLAIN).unwrap();
    let identity_bytes = std::fs::read(dir.join("identity.dpapi")).unwrap();
    let old_uuid = "00000000-0000-4000-8000-0000000000aa";
    let old_pins = BTreeMap::from([("http://127.0.0.1:9".to_owned(), old_uuid.to_owned())]);
    std::fs::write(
        dir.join("server-pins.json"),
        serde_json::to_vec(&old_pins).unwrap(),
    )
    .unwrap();
    let initial_pins = std::fs::read(dir.join("server-pins.json")).unwrap();

    // 1) First connection, user declines: no Auth (synthetic test proves this),
    // no pin files saved, old files untouched.
    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<TrustPrompt>();
    let (decision_tx, decision_rx) = std::sync::mpsc::channel::<bool>();
    let decision_rx = Mutex::new(decision_rx);
    let options = client_options(&dir, server.tls_port)
        .with_confirm_new_servers(true)
        .with_trust_confirm(Arc::new(move |p| {
            prompt_tx.send(p.clone()).unwrap();
            Ok(decision_rx.lock().unwrap().recv().unwrap())
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let prompt = tokio::time::timeout(Duration::from_secs(8), prompt_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt.server_id, expected.server_id);
    assert_eq!(prompt.fingerprint, expected.fingerprint);
    assert_eq!(prompt.kind, TrustPromptKind::ConfirmNewServer);
    assert_eq!(prompt.old_server_id, None);
    assert!(prompt.previous_fingerprints.is_empty());
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        initial_pins
    );
    assert!(!tls::cert_pins_path(&dir).exists());
    decision_tx.send(false).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert!(status.message.contains("未确认"), "{}", status.message);
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        initial_pins
    );
    assert!(!tls::cert_pins_path(&dir).exists());

    // 2) First connection, user confirms: connect, save both pins, only in the
    // expected places.
    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<TrustPrompt>();
    let (decision_tx, decision_rx) = std::sync::mpsc::channel::<bool>();
    let decision_rx = Mutex::new(decision_rx);
    let options = client_options(&dir, server.tls_port)
        .with_confirm_new_servers(true)
        .with_trust_confirm(Arc::new(move |p| {
            prompt_tx.send(p.clone()).unwrap();
            Ok(decision_rx.lock().unwrap().recv().unwrap())
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let prompt = tokio::time::timeout(Duration::from_secs(8), prompt_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt.kind, TrustPromptKind::ConfirmNewServer);
    assert_eq!(prompt.fingerprint, expected.fingerprint);
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        initial_pins
    );
    assert!(!tls::cert_pins_path(&dir).exists());
    decision_tx.send(true).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    assert_eq!(status.server_id, expected.server_id);
    assert_eq!(
        std::fs::read(dir.join("settings.json")).unwrap(),
        settings_bytes
    );
    assert_eq!(
        std::fs::read(dir.join("identity.dpapi")).unwrap(),
        identity_bytes
    );
    let saved_pins: BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(dir.join("server-pins.json")).unwrap()).unwrap();
    let new_origin = format!("https://127.0.0.1:{}", server.tls_port);
    assert_eq!(
        saved_pins.get("http://127.0.0.1:9").map(String::as_str),
        Some(old_uuid)
    );
    assert_eq!(
        saved_pins.get(&new_origin).map(String::as_str),
        Some(expected.server_id.as_str())
    );
    assert_eq!(
        tls::load_cert_pins(&dir)
            .unwrap()
            .get(&expected.server_id)
            .unwrap(),
        &vec![expected.fingerprint.clone()]
    );
    let after_first = [
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
        std::fs::read(dir.join("settings.json")).unwrap(),
        std::fs::read(dir.join("identity.dpapi")).unwrap(),
    ];
    drop(connection);
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 3) Reconnect without any confirmation: pins are already trusted; all
    // files stay byte-for-byte identical and the prompt is never called.
    let prompts = Arc::new(AtomicUsize::new(0));
    let prompts_for_cb = prompts.clone();
    let options = client_options(&dir, server.tls_port).with_trust_confirm(Arc::new(move |_| {
        prompts_for_cb.fetch_add(1, Ordering::SeqCst);
        Ok(false)
    }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        after_first[0]
    );
    assert_eq!(
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
        after_first[1]
    );
    assert_eq!(
        std::fs::read(dir.join("settings.json")).unwrap(),
        after_first[2]
    );
    assert_eq!(
        std::fs::read(dir.join("identity.dpapi")).unwrap(),
        after_first[3]
    );
    let _ = &initial_pins;
    let _ = &identity_bytes;
    let _ = &settings_bytes;
    let _ = &old_pins;
    drop(connection);
    server.stop();
}

#[tokio::test]
async fn real_default_first_use_silently_remembers_notice_once_and_reconnect_unchanged() {
    let Some(binary) = server_binary() else {
        eprintln!(
            "skipping real TLS interop: YCALL_SERVER_BIN not set and sibling server build absent"
        );
        return;
    };
    let server_temp = TempDir::new("server-silent-tofu");
    let mut server = Server::start_fresh(&binary, server_temp.path());
    let expected = server.cert_info().unwrap();
    let temp = TempDir::new("silent-tofu");
    let dir = temp.path().join("client");
    let _identity = Identity::load(&dir, &PLAIN).unwrap();

    let prompts = Arc::new(AtomicUsize::new(0));
    let prompts_for_cb = prompts.clone();
    let notices = Arc::new(Mutex::new(Vec::<tls::CertInfo>::new()));
    let notices_for_cb = notices.clone();
    let options = client_options(&dir, server.tls_port)
        .with_trust_confirm(Arc::new(move |_| {
            prompts_for_cb.fetch_add(1, Ordering::SeqCst);
            Ok(false)
        }))
        .with_trust_notice(Arc::new(move |cert| {
            notices_for_cb.lock().unwrap().push(cert.clone());
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    assert_eq!(status.server_id, expected.server_id);
    assert_eq!(
        prompts.load(Ordering::SeqCst),
        0,
        "default first use is silent"
    );
    let notice_list = notices.lock().unwrap().clone();
    assert_eq!(
        notice_list,
        vec![expected.clone()],
        "exactly one notice, full identity"
    );
    let origin = format!("https://127.0.0.1:{}", server.tls_port);
    let origins: BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(dir.join("server-pins.json")).unwrap()).unwrap();
    assert_eq!(
        origins.get(&origin).map(String::as_str),
        Some(expected.server_id.as_str())
    );
    assert_eq!(
        tls::load_cert_pins(&dir)
            .unwrap()
            .get(&expected.server_id)
            .unwrap(),
        &vec![expected.fingerprint.clone()]
    );
    let pins_after_first = std::fs::read(dir.join("server-pins.json")).unwrap();
    let certs_after_first = std::fs::read(tls::cert_pins_path(&dir)).unwrap();
    drop(connection);
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Reconnect with existing pins: no prompt, no notice, and no file rewrite.
    let prompts = Arc::new(AtomicUsize::new(0));
    let prompts_for_cb = prompts.clone();
    let notices = Arc::new(AtomicUsize::new(0));
    let notices_for_cb = notices.clone();
    let options = client_options(&dir, server.tls_port)
        .with_trust_confirm(Arc::new(move |_| {
            prompts_for_cb.fetch_add(1, Ordering::SeqCst);
            Ok(false)
        }))
        .with_trust_notice(Arc::new(move |_| {
            notices_for_cb.fetch_add(1, Ordering::SeqCst);
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
    assert_eq!(notices.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        pins_after_first
    );
    assert_eq!(
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
        certs_after_first
    );
    drop(connection);
    server.stop();
}

#[tokio::test]
async fn real_confirmation_longer_than_connect_and_server_auth_timeouts_still_succeeds() {
    let Some(binary) = server_binary() else {
        eprintln!(
            "skipping real TLS interop: YCALL_SERVER_BIN not set and sibling server build absent"
        );
        return;
    };
    let server_temp = TempDir::new("server-slow-confirm");
    let mut server = Server::start_fresh(&binary, server_temp.path());
    let expected = server.cert_info().unwrap();
    let temp = TempDir::new("slow-confirm");
    let dir = temp.path().join("client");
    let _identity = Identity::load(&dir, &PLAIN).unwrap();

    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<TrustPrompt>();
    let (decision_tx, decision_rx) = std::sync::mpsc::channel::<bool>();
    let decision_rx = Mutex::new(decision_rx);
    let options = client_options(&dir, server.tls_port)
        .with_confirm_new_servers(true)
        .with_trust_confirm(Arc::new(move |p| {
            prompt_tx.send(p.clone()).unwrap();
            Ok(decision_rx.lock().unwrap().recv().unwrap())
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let prompt = tokio::time::timeout(Duration::from_secs(8), prompt_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt.server_id, expected.server_id);
    assert_eq!(prompt.fingerprint, expected.fingerprint);
    assert_eq!(prompt.kind, TrustPromptKind::ConfirmNewServer);
    assert!(!tls::cert_pins_path(&dir).exists());
    assert!(!dir.join("server-pins.json").exists());

    // Keep the human prompt open beyond the client's connect timeout (10 s),
    // handshake timeout (12 s), and the real server's 15 s Challenge -> Auth +
    // admission budget. The probe socket is already closed, so only the
    // independent confirmation window is running.
    tokio::time::sleep(Duration::from_secs(16)).await;
    assert!(!tls::cert_pins_path(&dir).exists());
    assert!(!dir.join("server-pins.json").exists());

    decision_tx.send(true).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    assert_eq!(status.server_id, expected.server_id);
    assert_eq!(
        tls::load_cert_pins(&dir)
            .unwrap()
            .get(&expected.server_id)
            .unwrap(),
        &vec![expected.fingerprint.clone()]
    );
    let origins: BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(dir.join("server-pins.json")).unwrap()).unwrap();
    assert_eq!(
        origins
            .get(&format!("https://127.0.0.1:{}", server.tls_port))
            .map(String::as_str),
        Some(expected.server_id.as_str())
    );
    drop(connection);
    server.stop();
}

#[tokio::test]
async fn real_trust_fingerprint_correct_wrong_and_malformed() {
    let Some(binary) = server_binary() else {
        eprintln!(
            "skipping real TLS interop: YCALL_SERVER_BIN not set and sibling server build absent"
        );
        return;
    };
    let server_temp = TempDir::new("server-preset");
    let mut server = Server::start_fresh(&binary, server_temp.path());
    let expected = server.cert_info().unwrap();
    let temp = TempDir::new("preset");
    let dir = temp.path().join("client");
    let _identity = Identity::load(&dir, &PLAIN).unwrap();

    // Malformed preset is rejected before opening a connection.
    let options = client_options(&dir, server.tls_port).with_trust_fingerprint("short");
    let error = Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy())
        .err()
        .unwrap();
    assert!(error.contains("43"), "{error}");

    // Wrong 43-character preset: fails after handshake, before Auth; no prompt,
    // no pin persistence.
    let prompts = Arc::new(AtomicUsize::new(0));
    let prompts_for_cb = prompts.clone();
    let options = client_options(&dir, server.tls_port)
        .with_confirm_new_servers(true)
        .with_trust_fingerprint("A".repeat(43))
        .with_trust_confirm(Arc::new(move |_| {
            prompts_for_cb.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert!(
        status.message.contains("--trust-fingerprint 不匹配"),
        "{}",
        status.message
    );
    assert!(
        status.message.contains(&expected.fingerprint),
        "{}",
        status.message
    );
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
    assert!(!tls::cert_pins_path(&dir).exists());
    assert!(!dir.join("server-pins.json").exists());

    // Correct preset skips even strict-mode first-use prompt, saves pins, and
    // reconnect needs no preset.
    let options = client_options(&dir, server.tls_port)
        .with_confirm_new_servers(true)
        .with_trust_fingerprint(expected.fingerprint.clone())
        .with_trust_confirm(Arc::new({
            let prompts = prompts.clone();
            move |_| {
                prompts.fetch_add(1, Ordering::SeqCst);
                Ok(false)
            }
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    assert_eq!(status.server_id, expected.server_id);
    assert_eq!(
        prompts.load(Ordering::SeqCst),
        0,
        "a matching preset must skip the strict first-use prompt"
    );
    let saved = [
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
    ];
    drop(connection);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let options = client_options(&dir, server.tls_port);
    assert!(options.trust_fingerprint.is_none());
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        saved[0]
    );
    assert_eq!(std::fs::read(tls::cert_pins_path(&dir)).unwrap(), saved[1]);
    drop(connection);
    server.stop();
}

#[tokio::test]
async fn real_fingerprint_change_on_reconnect_terminates_emits_event_and_preserves_pins() {
    let Some(binary) = server_binary() else {
        eprintln!(
            "skipping real TLS interop: YCALL_SERVER_BIN not set and sibling server build absent"
        );
        return;
    };
    let server_temp = TempDir::new("server-rotate");
    let mut server = Server::start_fresh(&binary, server_temp.path());
    let old = server.cert_info().unwrap();
    let temp = TempDir::new("rotate-event");
    let dir = temp.path().join("client");
    let _identity = Identity::load(&dir, &PLAIN).unwrap();
    let prompts = Arc::new(AtomicUsize::new(0));
    let prompts_for_cb = prompts.clone();
    let options = client_options(&dir, server.tls_port).with_trust_confirm(Arc::new(move |_| {
        prompts_for_cb.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
    let pins_before = std::fs::read(dir.join("server-pins.json")).unwrap();
    let certs_before = std::fs::read(tls::cert_pins_path(&dir)).unwrap();
    let mut events = connection.subscribe();

    // Rotate the server key/cert (same DB => same UUID) while connected. Auto
    // reconnect must terminate without prompting/accepting and emit one event.
    let started = Instant::now();
    server.restart(true);
    let new = server.cert_info().unwrap();
    assert_eq!(new.server_id, old.server_id);
    assert_ne!(new.fingerprint, old.fingerprint);
    let event = wait_event(&mut events, Duration::from_secs(12)).await;
    let change = match event {
        ConnectionEvent::ServerIdentityChanged(change) => change,
        other => panic!("unexpected connection event: {other:?}"),
    };
    assert_eq!(change.kind, IdentityChangeKind::FingerprintChanged);
    assert_eq!(change.old_server_id, old.server_id);
    assert_eq!(change.new_server_id, new.server_id);
    assert_eq!(change.old_fingerprints, vec![old.fingerprint.clone()]);
    assert_eq!(change.new_fingerprint, new.fingerprint);
    assert_eq!(change.old_fingerprints[0].len(), 43);
    assert_eq!(change.new_fingerprint.len(), 43);
    let status = wait_status(&connection, Duration::from_secs(12), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert_eq!(status.phase, "disconnected", "{}", status.message);
    assert!(status.message.contains("指纹已改变"), "{}", status.message);
    assert!(
        status.message.contains("自动重连已终止"),
        "{}",
        status.message
    );
    assert!(
        status.message.contains("未自动接受变更"),
        "{}",
        status.message
    );
    assert!(status.message.contains("未修改记录"), "{}", status.message);
    assert!(
        status.message.contains("未自动替换 pin"),
        "{}",
        status.message
    );
    assert!(
        status.message.contains(&old.fingerprint),
        "{}",
        status.message
    );
    assert!(
        status.message.contains(&new.fingerprint),
        "{}",
        status.message
    );
    assert!(
        started.elapsed() < Duration::from_secs(7),
        "mismatch retried for {:?}",
        started.elapsed()
    );
    assert_eq!(
        prompts.load(Ordering::SeqCst),
        0,
        "auto reconnect must not prompt"
    );
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        pins_before
    );
    assert_eq!(
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
        certs_before
    );
    drop(connection);
    server.stop();
}

#[tokio::test]
async fn real_fingerprint_change_manual_warns_declines_then_acceptance_updates_pins() {
    let Some(binary) = server_binary() else {
        eprintln!(
            "skipping real TLS interop: YCALL_SERVER_BIN not set and sibling server build absent"
        );
        return;
    };
    let server_temp = TempDir::new("server-rotate-manual");
    let mut server = Server::start_fresh(&binary, server_temp.path());
    let old = server.cert_info().unwrap();
    let temp = TempDir::new("rotate-manual");
    let dir = temp.path().join("client");
    let _identity = Identity::load(&dir, &PLAIN).unwrap();
    let connection = Connection::start_with_policy(
        dir.clone(),
        client_options(&dir, server.tls_port),
        &PLAIN,
        fast_policy(),
    )
    .unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    let pins_before = std::fs::read(dir.join("server-pins.json")).unwrap();
    let certs_before = std::fs::read(tls::cert_pins_path(&dir)).unwrap();
    drop(connection);
    tokio::time::sleep(Duration::from_millis(150)).await;

    server.restart(true);
    let new = server.cert_info().unwrap();
    assert_eq!(new.server_id, old.server_id);
    assert_ne!(new.fingerprint, old.fingerprint);

    // Declining the warning must not touch either pin file.
    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<TrustPrompt>();
    let (decision_tx, decision_rx) = std::sync::mpsc::channel::<bool>();
    let decision_rx = Mutex::new(decision_rx);
    let options = client_options(&dir, server.tls_port).with_trust_confirm(Arc::new(move |p| {
        prompt_tx.send(p.clone()).unwrap();
        Ok(decision_rx.lock().unwrap().recv().unwrap())
    }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let prompt = tokio::time::timeout(Duration::from_secs(8), prompt_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        prompt.kind,
        TrustPromptKind::IdentityChange(IdentityChangeKind::FingerprintChanged)
    );
    assert_eq!(prompt.server_id, new.server_id);
    assert_eq!(prompt.fingerprint, new.fingerprint);
    assert_eq!(prompt.previous_fingerprints, vec![old.fingerprint.clone()]);
    assert_eq!(prompt.old_server_id, None);
    assert_eq!(prompt.fingerprint.len(), 43);
    assert_eq!(prompt.previous_fingerprints[0].len(), 43);
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        pins_before
    );
    assert_eq!(
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
        certs_before
    );
    decision_tx.send(false).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert!(
        status.message.contains("未确认服务器身份变化"),
        "{}",
        status.message
    );
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        pins_before
    );
    assert_eq!(
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
        certs_before
    );
    drop(connection);

    // Accepting the warning updates the same UUID's pin to the new fingerprint.
    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<TrustPrompt>();
    let (decision_tx, decision_rx) = std::sync::mpsc::channel::<bool>();
    let decision_rx = Mutex::new(decision_rx);
    let options = client_options(&dir, server.tls_port).with_trust_confirm(Arc::new(move |p| {
        prompt_tx.send(p.clone()).unwrap();
        Ok(decision_rx.lock().unwrap().recv().unwrap())
    }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let prompt = tokio::time::timeout(Duration::from_secs(8), prompt_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        prompt.kind,
        TrustPromptKind::IdentityChange(IdentityChangeKind::FingerprintChanged)
    );
    assert_eq!(prompt.fingerprint, new.fingerprint);
    assert_eq!(prompt.previous_fingerprints, vec![old.fingerprint.clone()]);
    decision_tx.send(true).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    assert_eq!(status.server_id, new.server_id);
    let origin = format!("https://127.0.0.1:{}", server.tls_port);
    let origins = read_origin_pins(&dir);
    assert_eq!(
        origins.get(&origin).map(String::as_str),
        Some(new.server_id.as_str())
    );
    let certs = tls::load_cert_pins(&dir).unwrap();
    assert_eq!(
        certs.get(&new.server_id),
        Some(&vec![new.fingerprint.clone()])
    );
    assert!(
        !certs
            .values()
            .flatten()
            .any(|fingerprint| fingerprint == &old.fingerprint),
        "old fingerprint must no longer be trusted after replacement"
    );
    let pins_after = std::fs::read(dir.join("server-pins.json")).unwrap();
    let certs_after = std::fs::read(tls::cert_pins_path(&dir)).unwrap();
    drop(connection);
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Later reconnect uses the updated pin without any prompt or rewrite.
    let prompts = Arc::new(AtomicUsize::new(0));
    let prompts_for_cb = prompts.clone();
    let options = client_options(&dir, server.tls_port).with_trust_confirm(Arc::new(move |_| {
        prompts_for_cb.fetch_add(1, Ordering::SeqCst);
        Ok(false)
    }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    assert_eq!(status.server_id, new.server_id);
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        pins_after
    );
    assert_eq!(
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
        certs_after
    );
    drop(connection);
    server.stop();
}

#[tokio::test]
async fn real_reset_pin_still_clears_and_reapplies_first_use_policy() {
    let Some(binary) = server_binary() else {
        eprintln!(
            "skipping real TLS interop: YCALL_SERVER_BIN not set and sibling server build absent"
        );
        return;
    };
    let server_temp = TempDir::new("server-reset");
    let mut server = Server::start_fresh(&binary, server_temp.path());
    let old = server.cert_info().unwrap();
    let temp = TempDir::new("reset-policy");
    let dir = temp.path().join("client");
    let _identity = Identity::load(&dir, &PLAIN).unwrap();
    let connection = Connection::start_with_policy(
        dir.clone(),
        client_options(&dir, server.tls_port),
        &PLAIN,
        fast_policy(),
    )
    .unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    drop(connection);
    tokio::time::sleep(Duration::from_millis(150)).await;

    server.restart(true);
    let new = server.cert_info().unwrap();
    assert_eq!(new.server_id, old.server_id);
    assert_ne!(new.fingerprint, old.fingerprint);
    let prompts = Arc::new(AtomicUsize::new(0));
    let prompts_for_cb = prompts.clone();
    let notices = Arc::new(Mutex::new(Vec::<tls::CertInfo>::new()));
    let notices_for_cb = notices.clone();
    let mut options = client_options(&dir, server.tls_port);
    options.reset_pin = Some(old.server_id.clone());
    options.trust_confirm = Some(Arc::new(move |_| {
        prompts_for_cb.fetch_add(1, Ordering::SeqCst);
        Ok(false)
    }));
    options.trust_notice = Some(Arc::new(move |cert| {
        notices_for_cb.lock().unwrap().push(cert.clone());
    }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    assert_eq!(status.server_id, new.server_id);
    assert_eq!(
        prompts.load(Ordering::SeqCst),
        0,
        "after reset, default first use is silent again"
    );
    assert_eq!(notices.lock().unwrap().clone(), vec![new.clone()]);
    assert_eq!(
        tls::load_cert_pins(&dir)
            .unwrap()
            .get(&new.server_id)
            .unwrap(),
        &vec![new.fingerprint.clone()]
    );
    let origins = read_origin_pins(&dir);
    assert_eq!(
        origins
            .get(&format!("https://127.0.0.1:{}", server.tls_port))
            .map(String::as_str),
        Some(new.server_id.as_str())
    );
    drop(connection);
    server.stop();
}

#[tokio::test]
async fn real_uuid_change_on_reconnect_terminates_emits_event_and_preserves_pins() {
    let Some(binary) = server_binary() else {
        eprintln!(
            "skipping real TLS interop: YCALL_SERVER_BIN not set and sibling server build absent"
        );
        return;
    };
    let old_temp = TempDir::new("server-uuid-old-event");
    let mut old_server = Server::start_fresh(&binary, old_temp.path());
    let old = old_server.cert_info().unwrap();
    let temp = TempDir::new("uuid-event");
    let dir = temp.path().join("client");
    let _identity = Identity::load(&dir, &PLAIN).unwrap();
    let prompts = Arc::new(AtomicUsize::new(0));
    let prompts_for_cb = prompts.clone();
    let options =
        client_options(&dir, old_server.tls_port).with_trust_confirm(Arc::new(move |_| {
            prompts_for_cb.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
    let pins_before = std::fs::read(dir.join("server-pins.json")).unwrap();
    let certs_before = std::fs::read(tls::cert_pins_path(&dir)).unwrap();
    let mut events = connection.subscribe();
    let tls_port = old_server.tls_port;
    let media_port = old_server.media_port;
    old_server.stop();
    let new_temp = TempDir::new("server-uuid-new-event");
    let mut new_server = Server::start(&binary, new_temp.path(), tls_port, media_port);
    let new = new_server.cert_info().unwrap();
    assert_ne!(new.server_id, old.server_id);

    let event = wait_event(&mut events, Duration::from_secs(15)).await;
    let change = match event {
        ConnectionEvent::ServerIdentityChanged(change) => change,
        other => panic!("unexpected connection event: {other:?}"),
    };
    assert_eq!(change.kind, IdentityChangeKind::ServerIdChanged);
    assert_eq!(change.old_server_id, old.server_id);
    assert_eq!(change.new_server_id, new.server_id);
    assert_eq!(change.old_fingerprints, vec![old.fingerprint.clone()]);
    assert_eq!(change.new_fingerprint, new.fingerprint);
    assert_eq!(change.old_fingerprints[0].len(), 43);
    assert_eq!(change.new_fingerprint.len(), 43);
    let status = wait_status(&connection, Duration::from_secs(12), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert_eq!(status.phase, "disconnected", "{}", status.message);
    assert!(status.message.contains("UUID 已改变"), "{}", status.message);
    assert!(
        status.message.contains("自动重连已终止"),
        "{}",
        status.message
    );
    assert!(
        status.message.contains("未自动接受变更"),
        "{}",
        status.message
    );
    assert!(status.message.contains("未修改记录"), "{}", status.message);
    assert!(
        status.message.contains("未自动替换 pin"),
        "{}",
        status.message
    );
    assert!(
        status.message.contains(&old.server_id),
        "{}",
        status.message
    );
    assert!(
        status.message.contains(&new.server_id),
        "{}",
        status.message
    );
    assert!(
        status.message.contains(&old.fingerprint),
        "{}",
        status.message
    );
    assert!(
        status.message.contains(&new.fingerprint),
        "{}",
        status.message
    );
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        pins_before
    );
    assert_eq!(
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
        certs_before
    );
    drop(connection);
    new_server.stop();
}

#[tokio::test]
async fn real_uuid_change_manual_warns_declines_then_acceptance_updates_origin_and_pin() {
    let Some(binary) = server_binary() else {
        eprintln!(
            "skipping real TLS interop: YCALL_SERVER_BIN not set and sibling server build absent"
        );
        return;
    };
    let old_temp = TempDir::new("server-uuid-old-manual");
    let mut old_server = Server::start_fresh(&binary, old_temp.path());
    let old = old_server.cert_info().unwrap();
    let temp = TempDir::new("uuid-manual");
    let dir = temp.path().join("client");
    let _identity = Identity::load(&dir, &PLAIN).unwrap();
    let connection = Connection::start_with_policy(
        dir.clone(),
        client_options(&dir, old_server.tls_port),
        &PLAIN,
        fast_policy(),
    )
    .unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    let pins_before = std::fs::read(dir.join("server-pins.json")).unwrap();
    let certs_before = std::fs::read(tls::cert_pins_path(&dir)).unwrap();
    drop(connection);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let tls_port = old_server.tls_port;
    let media_port = old_server.media_port;
    old_server.stop();
    let new_temp = TempDir::new("server-uuid-new-manual");
    let mut new_server = Server::start(&binary, new_temp.path(), tls_port, media_port);
    let new = new_server.cert_info().unwrap();
    assert_ne!(new.server_id, old.server_id);
    let origin = format!("https://127.0.0.1:{tls_port}");

    // Declining the UUID-change warning preserves both old records.
    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<TrustPrompt>();
    let (decision_tx, decision_rx) = std::sync::mpsc::channel::<bool>();
    let decision_rx = Mutex::new(decision_rx);
    let options = client_options(&dir, tls_port).with_trust_confirm(Arc::new(move |p| {
        prompt_tx.send(p.clone()).unwrap();
        Ok(decision_rx.lock().unwrap().recv().unwrap())
    }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let prompt = tokio::time::timeout(Duration::from_secs(8), prompt_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        prompt.kind,
        TrustPromptKind::IdentityChange(IdentityChangeKind::ServerIdChanged)
    );
    assert_eq!(prompt.server_id, new.server_id);
    assert_eq!(
        prompt.old_server_id.as_deref(),
        Some(old.server_id.as_str())
    );
    assert_eq!(prompt.fingerprint, new.fingerprint);
    assert_eq!(prompt.previous_fingerprints, vec![old.fingerprint.clone()]);
    assert_eq!(prompt.fingerprint.len(), 43);
    assert_eq!(prompt.previous_fingerprints[0].len(), 43);
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        pins_before
    );
    assert_eq!(
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
        certs_before
    );
    decision_tx.send(false).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert!(
        status.message.contains("未确认服务器身份变化"),
        "{}",
        status.message
    );
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        pins_before
    );
    assert_eq!(
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
        certs_before
    );
    drop(connection);

    // Accepting rebinds the origin and writes the new UUID's pin, keeping the
    // old UUID's certificate record for explicit --reset-pin cleanup.
    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<TrustPrompt>();
    let (decision_tx, decision_rx) = std::sync::mpsc::channel::<bool>();
    let decision_rx = Mutex::new(decision_rx);
    let options = client_options(&dir, tls_port).with_trust_confirm(Arc::new(move |p| {
        prompt_tx.send(p.clone()).unwrap();
        Ok(decision_rx.lock().unwrap().recv().unwrap())
    }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let prompt = tokio::time::timeout(Duration::from_secs(8), prompt_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        prompt.kind,
        TrustPromptKind::IdentityChange(IdentityChangeKind::ServerIdChanged)
    );
    assert_eq!(prompt.server_id, new.server_id);
    assert_eq!(
        prompt.old_server_id.as_deref(),
        Some(old.server_id.as_str())
    );
    decision_tx.send(true).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    assert_eq!(status.server_id, new.server_id);
    let origins = read_origin_pins(&dir);
    assert_eq!(
        origins.get(&origin).map(String::as_str),
        Some(new.server_id.as_str())
    );
    let certs = tls::load_cert_pins(&dir).unwrap();
    assert_eq!(
        certs.get(&new.server_id),
        Some(&vec![new.fingerprint.clone()])
    );
    assert_eq!(
        certs.get(&old.server_id),
        Some(&vec![old.fingerprint.clone()]),
        "old UUID certificate record stays until --reset-pin"
    );
    let pins_after = std::fs::read(dir.join("server-pins.json")).unwrap();
    let certs_after = std::fs::read(tls::cert_pins_path(&dir)).unwrap();
    drop(connection);
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Later reconnect trusts the new identity silently and leaves files intact.
    let prompts = Arc::new(AtomicUsize::new(0));
    let prompts_for_cb = prompts.clone();
    let options = client_options(&dir, tls_port).with_trust_confirm(Arc::new(move |_| {
        prompts_for_cb.fetch_add(1, Ordering::SeqCst);
        Ok(false)
    }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, fast_policy()).unwrap();
    let status = wait_status(&connection, Duration::from_secs(8), |s| {
        s.phase == "connected" && s.snapshot.is_some()
    })
    .await;
    assert_eq!(status.phase, "connected", "{}", status.message);
    assert_eq!(status.server_id, new.server_id);
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        pins_after
    );
    assert_eq!(
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
        certs_after
    );
    drop(connection);
    new_server.stop();
}
