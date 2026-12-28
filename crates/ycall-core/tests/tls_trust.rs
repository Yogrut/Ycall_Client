use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256, SanType, date_time_ymd};
use rustls::ServerConfig;
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::Message;
use x509_parser::certificate::X509Certificate;
use x509_parser::prelude::FromDer;
use ycall_core::tls::{
    self, CertPins, PinVerifier, TlsFailure, TlsObservation, TrustPrompt, client_config,
    is_valid_fingerprint, load_cert_pins, remember_cert_pin, replace_cert_pin, reset_pin,
    server_cert_info,
};
use ycall_core::{
    Bookmark, Connection, DEFAULT_CONTROL_PORT, Identity, IdentityChangeKind, KeyProtection,
    ReconnectPolicy, TrustPromptKind, bookmark_options, origin, platform,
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
            "ycall-tls-test-{tag}-{}-{nanos}",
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

fn server_id(index: u8) -> String {
    format!("00000000-0000-4000-8000-{index:012}")
}

#[derive(Clone)]
struct CertMaterial {
    pem: String,
    der: Vec<u8>,
    key_der: Vec<u8>,
    fingerprint: String,
}

fn cert_material(uri: &str, expired: bool) -> CertMaterial {
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let mut params = CertificateParams::new(Vec::new()).unwrap();
    if expired {
        params.not_before = date_time_ymd(2020, 1, 1);
        params.not_after = date_time_ymd(2021, 1, 1);
    } else {
        params.not_before = date_time_ymd(2025, 1, 1);
        params.not_after = date_time_ymd(2035, 1, 1);
    }
    let value: rcgen::string::Ia5String = uri.try_into().unwrap();
    params.subject_alt_names = vec![SanType::URI(value)];
    let cert = params.self_signed(&key_pair).unwrap();
    let der = cert.der().to_vec();
    let (_, parsed) = X509Certificate::from_der(&der).unwrap();
    let fingerprint = URL_SAFE_NO_PAD.encode(Sha256::digest(parsed.public_key().raw));
    CertMaterial {
        pem: cert.pem(),
        der,
        key_der: key_pair.serialize_der(),
        fingerprint,
    }
}

fn cert_for(index: u8) -> CertMaterial {
    cert_material(&format!("urn:ycall:server:{}", server_id(index)), false)
}

fn verify(
    pins: &CertPins,
    expected: Option<&str>,
    cert: &CertMaterial,
) -> (Result<(), String>, TlsObservation) {
    let observation = Arc::new(Mutex::new(TlsObservation::default()));
    let verifier = PinVerifier::new(
        pins.clone(),
        expected.map(str::to_owned),
        observation.clone(),
    );
    let result = verifier
        .verify_server_cert(
            &CertificateDer::from(cert.der.clone()),
            &[],
            &ServerName::try_from("ycall.invalid").unwrap(),
            &[],
            UnixTime::now(),
        )
        .map(|_| ())
        .map_err(|error| error.to_string());
    let observation = observation.lock().unwrap().clone();
    (result, observation)
}

#[test]
fn certificate_identity_checks_spki_san_and_validity() {
    let uuid = server_id(1);
    let uri = format!("urn:ycall:server:{uuid}");
    let valid = cert_material(&uri, false);
    let info = server_cert_info(&valid.der).unwrap();
    assert_eq!(info.server_id, uuid);
    assert_eq!(info.fingerprint, valid.fingerprint);
    assert_eq!(info.fingerprint.len(), 43);
    assert!(is_valid_fingerprint(&info.fingerprint));
    assert_eq!(
        tls::certificate_info_from_pem(&valid.pem)
            .unwrap()
            .fingerprint,
        valid.fingerprint
    );

    for bad in [
        "not a service uri",
        "urn:ycall:server:not-a-uuid",
        "urn:ycall:server:00000000-0000-4000-8000-00000000000A",
        "urn:ycall:server:00000000-0000-4000-8000-000000000001/extra",
    ] {
        let material = cert_material(bad, false);
        assert!(
            server_cert_info(&material.der).is_err(),
            "accepted invalid SAN {bad}"
        );
    }
    let expired = cert_material(&uri, true);
    let error = server_cert_info(&expired.der).unwrap_err();
    assert!(error.contains("过期"), "{error}");
    assert!(!is_valid_fingerprint("short"));
    assert!(!is_valid_fingerprint(&format!("{}=", "A".repeat(42))));
}

#[test]
fn verifier_accepts_only_matching_spki_and_expected_uuid() {
    let uuid = server_id(1);
    let cert = cert_for(1);
    let mut pins = BTreeMap::new();
    pins.insert(uuid.clone(), vec![cert.fingerprint.clone()]);

    let (result, observation) = verify(&pins, Some(&uuid), &cert);
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(observation.cert.as_ref().unwrap().server_id, uuid);
    assert!(observation.failure.is_none());

    let mut wrong = cert.clone();
    wrong.der = cert_for(2).der;
    wrong.fingerprint = cert_for(2).fingerprint;
    let (result, observation) = verify(&pins, Some(&uuid), &wrong);
    assert!(result.unwrap_err().contains("UUID 已改变"));
    assert!(matches!(
        observation.failure,
        Some(TlsFailure::ServerIdChanged { .. })
    ));

    let mut wrong_pin = pins.clone();
    wrong_pin.insert(uuid.clone(), vec!["A".repeat(43)]);
    let (result, observation) = verify(&wrong_pin, Some(&uuid), &cert);
    let error = result.unwrap_err();
    assert!(error.contains("指纹已改变"), "{error}");
    assert!(error.contains(&cert.fingerprint), "{error}");
    assert!(error.contains(&"A".repeat(43)), "{error}");
    assert!(matches!(
        observation.failure,
        Some(TlsFailure::FingerprintChanged { .. })
    ));

    let (result, observation) = verify(&BTreeMap::new(), None, &cert);
    assert!(
        result.is_ok(),
        "provisional TOFU certificate must pass handshake"
    );
    assert!(observation.cert.is_some());
    assert!(observation.failure.is_none());

    let expired = cert_material(&format!("urn:ycall:server:{uuid}"), true);
    let (result, observation) = verify(&pins, Some(&uuid), &expired);
    assert!(result.unwrap_err().contains("证书无效"));
    assert!(matches!(observation.failure, Some(TlsFailure::Invalid(_))));
}

#[test]
fn server_certs_store_is_atomic_bounded_and_fail_closed() {
    let temp = TempDir::new("cert-store");
    let dir = temp.path();
    assert!(load_cert_pins(dir).unwrap().is_empty());

    let uuid = server_id(1);
    let cert = cert_for(1);
    remember_cert_pin(dir, &uuid, &cert.fingerprint).unwrap();
    let first = std::fs::read(tls::cert_pins_path(dir)).unwrap();
    assert_eq!(
        load_cert_pins(dir).unwrap().get(&uuid).unwrap(),
        &vec![cert.fingerprint.clone()]
    );
    // Repeating the exact pin is a no-op and preserves the file bytes.
    remember_cert_pin(dir, &uuid, &cert.fingerprint).unwrap();
    assert_eq!(std::fs::read(tls::cert_pins_path(dir)).unwrap(), first);
    // A live connection may never overwrite/extend an existing UUID's pin.
    let other = cert_for(2);
    let error = remember_cert_pin(dir, &uuid, &other.fingerprint).unwrap_err();
    assert!(error.contains("拒绝覆盖"), "{error}");
    assert_eq!(std::fs::read(tls::cert_pins_path(dir)).unwrap(), first);

    // Corrupt file: error, original bytes preserved.
    let path = tls::cert_pins_path(dir);
    std::fs::write(&path, b"not json").unwrap();
    let corrupt = std::fs::read(&path).unwrap();
    assert!(load_cert_pins(dir).is_err());
    assert!(remember_cert_pin(dir, &uuid, &cert.fingerprint).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), corrupt);
    std::fs::write(&path, &first).unwrap();

    // Oversize file: error, original bytes preserved.
    let oversize = vec![b' '; tls::MAX_CERT_PINS_BYTES + 1];
    std::fs::write(&path, &oversize).unwrap();
    assert!(load_cert_pins(dir).is_err());
    assert!(remember_cert_pin(dir, &server_id(3), &cert.fingerprint).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), oversize);
    std::fs::write(&path, &first).unwrap();

    // 100 UUID limit: existing file is readable; adding the 101st fails and
    // leaves the original file untouched.
    let mut full = BTreeMap::new();
    for index in 0..100u8 {
        full.insert(
            format!("00000000-0000-4000-9000-{index:012}"),
            vec![cert.fingerprint.clone()],
        );
    }
    std::fs::write(&path, serde_json::to_vec(&full).unwrap()).unwrap();
    let before = std::fs::read(&path).unwrap();
    assert_eq!(load_cert_pins(dir).unwrap().len(), 100);
    assert!(remember_cert_pin(dir, &server_id(200), &cert.fingerprint).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    // Invalid fingerprint list is rejected fail-closed too.
    let mut bad = BTreeMap::new();
    bad.insert(uuid.clone(), vec!["not-a-fingerprint".to_owned()]);
    std::fs::write(&path, serde_json::to_vec(&bad).unwrap()).unwrap();
    let bad_bytes = std::fs::read(&path).unwrap();
    assert!(load_cert_pins(dir).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bad_bytes);
    // No temporary file is left behind by a failed/successful operation.
    let leftovers: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn reset_removes_only_the_explicit_uuid_and_its_origin_entries() {
    let temp = TempDir::new("reset");
    let dir = temp.path();
    let uuid_a = server_id(1);
    let uuid_b = server_id(2);
    let cert_a = cert_for(1);
    let cert_b = cert_for(2);
    remember_cert_pin(dir, &uuid_a, &cert_a.fingerprint).unwrap();
    remember_cert_pin(dir, &uuid_b, &cert_b.fingerprint).unwrap();
    std::fs::write(
        dir.join("server-pins.json"),
        serde_json::to_vec(&BTreeMap::from([
            ("https://a.example".to_owned(), uuid_a.clone()),
            ("https://b.example".to_owned(), uuid_b.clone()),
            ("http://legacy.example".to_owned(), uuid_a.clone()),
        ]))
        .unwrap(),
    )
    .unwrap();

    let report = reset_pin(dir, &uuid_a).unwrap();
    assert!(report.cert_removed);
    assert_eq!(report.origins_removed, 2);
    let pins = load_cert_pins(dir).unwrap();
    assert!(!pins.contains_key(&uuid_a));
    assert!(pins.contains_key(&uuid_b));
    let origins: BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(dir.join("server-pins.json")).unwrap()).unwrap();
    assert_eq!(origins.len(), 1);
    assert!(origins.contains_key("https://b.example"));
    // Repeating the reset, or a typo UUID, is rejected without touching files.
    let pin_bytes = std::fs::read(dir.join("server-pins.json")).unwrap();
    let cert_bytes = std::fs::read(tls::cert_pins_path(dir)).unwrap();
    assert!(reset_pin(dir, &uuid_a).is_err());
    assert!(reset_pin(dir, "not-a-uuid").is_err());
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        pin_bytes
    );
    assert_eq!(std::fs::read(tls::cert_pins_path(dir)).unwrap(), cert_bytes);
}

#[test]
fn replace_cert_pin_replaces_only_the_confirmed_uuid_and_keeps_other_records() {
    let temp = TempDir::new("replace-pin");
    let dir = temp.path();
    let uuid_a = server_id(1);
    let uuid_b = server_id(2);
    let old = cert_for(1);
    let new = cert_for(1);
    let other = cert_for(2);
    assert_ne!(old.fingerprint, new.fingerprint);
    remember_cert_pin(dir, &uuid_a, &old.fingerprint).unwrap();
    remember_cert_pin(dir, &uuid_b, &other.fingerprint).unwrap();

    replace_cert_pin(dir, &uuid_a, &new.fingerprint).unwrap();
    let pins = load_cert_pins(dir).unwrap();
    assert_eq!(pins.get(&uuid_a), Some(&vec![new.fingerprint.clone()]));
    assert_eq!(
        pins.get(&uuid_b),
        Some(&vec![other.fingerprint.clone()]),
        "other UUID records must be preserved"
    );
}

fn policy_options(address: &str) -> ycall_core::Options {
    let bookmark = Bookmark {
        address: address.into(),
        nickname: "tls-test".into(),
        ..Bookmark::default()
    };
    bookmark_options(&bookmark, platform()).unwrap()
}

#[test]
fn origin_and_plaintext_policy_default_to_https_and_reject_non_loopback() {
    let temp_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    assert_eq!(
        origin(&format!("voice.example:{temp_port}")).unwrap(),
        format!("https://voice.example:{temp_port}")
    );
    assert_eq!(
        origin("wss://voice.example:443").unwrap(),
        "https://voice.example"
    );
    assert_eq!(
        origin("voice.example").unwrap(),
        format!("https://voice.example:{DEFAULT_CONTROL_PORT}")
    );
    assert_eq!(
        origin("https://voice.example:443").unwrap(),
        "https://voice.example",
        "an explicit 443 must not be replaced by the default control port"
    );
    assert_eq!(
        origin(&format!("127.0.0.1:{temp_port}")).unwrap(),
        format!("https://127.0.0.1:{temp_port}")
    );
    assert_eq!(
        origin("ws://127.0.0.1").unwrap(),
        format!("http://127.0.0.1:{DEFAULT_CONTROL_PORT}")
    );
    assert_eq!(
        origin("http://127.0.0.1").unwrap(),
        format!("http://127.0.0.1:{DEFAULT_CONTROL_PORT}")
    );
    for bad in [
        "",
        "ftp://voice.example:21",
        "https://user@voice.example:443",
        "https://voice.example:443/x",
    ] {
        assert!(origin(bad).is_err(), "{bad}");
    }
    assert!(ycall_core::is_loopback_origin(&format!(
        "http://127.0.0.1:{DEFAULT_CONTROL_PORT}"
    )));
    assert!(ycall_core::is_loopback_origin(&format!(
        "http://[::1]:{DEFAULT_CONTROL_PORT}"
    )));
    assert!(!ycall_core::is_loopback_origin(&format!(
        "http://192.0.2.1:{DEFAULT_CONTROL_PORT}"
    )));

    let temp = TempDir::new("policy");
    let policy = ReconnectPolicy::default();
    let dir = temp.path().join("client");
    // Plaintext without the explicit flag is rejected before any network I/O.
    let error = Connection::start_with_policy(
        dir.clone(),
        policy_options("http://127.0.0.1"),
        &PLAIN,
        policy,
    )
    .err()
    .unwrap();
    assert!(error.contains("未加密"), "{error}");
    // Non-loopback plaintext is rejected even with --allow-insecure, with warning.
    let mut options = policy_options("http://192.0.2.1");
    options.allow_insecure = true;
    let error = Connection::start_with_policy(dir.clone(), options, &PLAIN, policy)
        .err()
        .unwrap();
    assert!(error.contains("警告"), "{error}");
    assert!(error.contains("非回环"), "{error}");
    // Loopback plaintext with the flag passes policy (connection itself may fail).
    let mut options = policy_options("http://127.0.0.1");
    options.allow_insecure = true;
    assert!(Connection::start_with_policy(dir.clone(), options, &PLAIN, policy).is_ok());
    // Invalid preset/reset values are rejected before any network attempt.
    let mut options = policy_options("https://127.0.0.1");
    options.trust_fingerprint = Some("not-43".into());
    assert!(
        Connection::start_with_policy(dir.clone(), options, &PLAIN, policy)
            .err()
            .unwrap()
            .contains("43")
    );
    let mut options = policy_options("https://127.0.0.1");
    options.reset_pin = Some("not-a-uuid".into());
    assert!(
        Connection::start_with_policy(dir, options, &PLAIN, policy)
            .err()
            .unwrap()
            .contains("UUID")
    );
}

#[tokio::test]
async fn corrupt_cert_pin_store_fails_closed_before_any_network_or_prompt() {
    let temp = TempDir::new("corrupt-store");
    let dir = temp.path().join("client");
    let _identity = Identity::load(&dir, &PLAIN).unwrap();
    let path = tls::cert_pins_path(&dir);
    let broken = b"not a pin store".to_vec();
    std::fs::write(&path, &broken).unwrap();
    let prompts = Arc::new(AtomicUsize::new(0));
    let prompts_for_cb = prompts.clone();
    let mut options = policy_options("https://127.0.0.1");
    options.trust_confirm = Some(Arc::new(move |_| {
        prompts_for_cb.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }));
    let connection =
        Connection::start_with_policy(dir, options, &PLAIN, ReconnectPolicy::default()).unwrap();
    let status = wait_until(&connection, Duration::from_secs(5), |status| {
        status.phase == "disconnected"
    })
    .await;
    assert!(status.message.contains("损坏"), "{}", status.message);
    assert!(
        status.message.contains("原文件已保留"),
        "{}",
        status.message
    );
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(&path).unwrap(), broken);
}

fn server_config(
    cert: &CertMaterial,
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> Arc<ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert.der.clone())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_der.clone())),
        )
        .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(config)
}

struct CaptureServer {
    addr: std::net::SocketAddr,
    records: Arc<Mutex<Vec<serde_json::Value>>>,
    resumed: Arc<Mutex<Vec<bool>>>,
    connections: Arc<AtomicUsize>,
    ws_established: Arc<AtomicUsize>,
    closed: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for CaptureServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl CaptureServer {
    fn auth_messages(&self) -> Vec<serde_json::Value> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .filter(|value| value["type"] == "auth")
            .cloned()
            .collect()
    }
}

async fn capture_server(
    cert: CertMaterial,
    challenge_server: String,
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> CaptureServer {
    capture_server_sequence(vec![cert], challenge_server, versions).await
}

/// Serve the first accepted connection with `certs[0]` and later connections
/// with the last certificate. This lets a test prove that the formal handshake
/// after TOFU confirmation is pinned to the just-confirmed certificate.
async fn capture_server_sequence(
    certs: Vec<CertMaterial>,
    challenge_server: String,
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> CaptureServer {
    assert!(!certs.is_empty());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptors: Vec<TlsAcceptor> = certs
        .iter()
        .map(|cert| TlsAcceptor::from(server_config(cert, versions)))
        .collect();
    let records = Arc::new(Mutex::new(Vec::new()));
    let resumed = Arc::new(Mutex::new(Vec::new()));
    let connections = Arc::new(AtomicUsize::new(0));
    let ws_established = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(AtomicUsize::new(0));
    let task_records = records.clone();
    let task_resumed = resumed.clone();
    let task_connections = connections.clone();
    let task_ws_established = ws_established.clone();
    let task_closed = closed.clone();
    let task = tokio::spawn(async move {
        use futures_util::{SinkExt, StreamExt};
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let index = task_connections.fetch_add(1, Ordering::SeqCst);
            let acceptor = acceptors[index.min(acceptors.len() - 1)].clone();
            let records = task_records.clone();
            let resumed = task_resumed.clone();
            let ws_established = task_ws_established.clone();
            let closed = task_closed.clone();
            let challenge_server = challenge_server.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(stream).await else {
                    return;
                };
                let was_resumed =
                    tls.get_ref().1.handshake_kind() == Some(rustls::HandshakeKind::Resumed);
                resumed.lock().unwrap().push(was_resumed);
                let Ok(mut ws) = tokio_tungstenite::accept_async(tls).await else {
                    return;
                };
                ws_established.fetch_add(1, Ordering::SeqCst);
                let nonce = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
                let challenge = serde_json::json!({
                    "type": "challenge",
                    "version": 1,
                    "server": challenge_server,
                    "nonce": nonce,
                    "password_required": false,
                    "channel_password_required": false,
                    "reconnect": true,
                });
                if ws
                    .send(Message::Text(challenge.to_string().into()))
                    .await
                    .is_err()
                {
                    closed.fetch_add(1, Ordering::SeqCst);
                    return;
                }
                while let Some(Ok(message)) = ws.next().await {
                    match message {
                        Message::Text(text) => {
                            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                                continue;
                            };
                            let is_auth = value["type"] == "auth";
                            records.lock().unwrap().push(value);
                            if is_auth {
                                let _ = ws
                                    .send(Message::Text(
                                        serde_json::json!({"type":"end","message":"capture done"})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                break;
                            }
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
                closed.fetch_add(1, Ordering::SeqCst);
            });
        }
    });
    CaptureServer {
        addr,
        records,
        resumed,
        connections,
        ws_established,
        closed,
        task,
    }
}

fn tls_bookmark(addr: std::net::SocketAddr) -> Bookmark {
    Bookmark {
        address: format!("https://{addr}"),
        nickname: "tls-test".into(),
        default_channel: "Voice".into(),
        ..Bookmark::default()
    }
}

async fn wait_until(
    connection: &Connection,
    timeout: Duration,
    predicate: impl Fn(&ycall_core::Status) -> bool,
) -> ycall_core::Status {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = connection.status_since(0)
            && (predicate(&status) || status.phase == "disconnected")
        {
            return status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timeout waiting for status"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Wait until every WebSocket the server accepted has also observed closure.
/// This is how tests prove an unauthenticated probe was closed before the
/// confirmation callback was asked to decide.
async fn wait_for_all_ws_closed(server: &CaptureServer) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let established = server.ws_established.load(Ordering::SeqCst);
        let closed = server.closed.load(Ordering::SeqCst);
        if established > 0 && closed == established {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "server-side WebSocket did not close before confirmation (established={established}, closed={closed})"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn seed_pins(dir: &Path, origin: &str, server_id: &str, fingerprints: &[String]) {
    std::fs::create_dir_all(dir).unwrap();
    let origins = BTreeMap::from([(origin.to_owned(), server_id.to_owned())]);
    std::fs::write(
        dir.join("server-pins.json"),
        serde_json::to_vec(&origins).unwrap(),
    )
    .unwrap();
    let mut certs = load_cert_pins(dir).unwrap();
    certs.insert(server_id.to_owned(), fingerprints.to_vec());
    std::fs::write(
        tls::cert_pins_path(dir),
        serde_json::to_vec(&certs).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn default_first_use_is_silent_and_sends_auth_without_prompt() {
    let uuid = server_id(5);
    let cert = cert_for(5);
    let server = capture_server(cert.clone(), uuid.clone(), &[&rustls::version::TLS13]).await;
    let temp = TempDir::new("silent");
    let dir = temp.path().join("client");
    let _identity = Identity::load(&dir, &PLAIN).unwrap();
    let prompts = Arc::new(AtomicUsize::new(0));
    let prompts_for_cb = prompts.clone();
    let notices = Arc::new(AtomicUsize::new(0));
    let notices_for_cb = notices.clone();
    let options = bookmark_options(&tls_bookmark(server.addr), &PLAIN)
        .unwrap()
        .with_trust_confirm(Arc::new(move |_| {
            prompts_for_cb.fetch_add(1, Ordering::SeqCst);
            Ok(false)
        }))
        .with_trust_notice(Arc::new(move |_| {
            notices_for_cb.fetch_add(1, Ordering::SeqCst);
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, ReconnectPolicy::default())
            .unwrap();
    let status = wait_until(&connection, Duration::from_secs(5), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert!(
        status.message.contains("capture done"),
        "{}",
        status.message
    );
    assert_eq!(
        prompts.load(Ordering::SeqCst),
        0,
        "default TOFU must not prompt"
    );
    assert_eq!(
        notices.load(Ordering::SeqCst),
        0,
        "no notice before a valid Welcome has saved pins"
    );
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
    assert_eq!(server.ws_established.load(Ordering::SeqCst), 1);
    let auths = server.auth_messages();
    assert_eq!(auths.len(), 1, "default first use must proceed to Auth");
    assert_eq!(auths[0]["type"], "auth");
    assert!(!dir.join("server-certs.json").exists());
}

#[tokio::test]
async fn strict_new_server_prompt_blocks_auth_until_confirmation_or_decline() {
    let uuid = server_id(1);
    let cert = cert_for(1);
    let server = capture_server(cert.clone(), uuid.clone(), &[&rustls::version::TLS13]).await;
    let temp = TempDir::new("prompt");
    let dir = temp.path().join("client");
    let _identity = Identity::load(&dir, &PLAIN).unwrap();
    let options = bookmark_options(&tls_bookmark(server.addr), &PLAIN).unwrap();
    assert!(options.trust_fingerprint.is_none());

    // Decline: the prompt must appear, no Auth may be sent, no pins saved.
    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<TrustPrompt>();
    let (decision_tx, decision_rx) = std::sync::mpsc::channel::<bool>();
    let decision_rx = Mutex::new(decision_rx);
    let options = options
        .with_confirm_new_servers(true)
        .with_trust_confirm(Arc::new(move |prompt| {
            prompt_tx.send(prompt.clone()).unwrap();
            Ok(decision_rx.lock().unwrap().recv().unwrap())
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, ReconnectPolicy::default())
            .unwrap();
    let prompt = tokio::time::timeout(Duration::from_secs(5), prompt_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt.server_id, uuid);
    assert_eq!(prompt.fingerprint, cert.fingerprint);
    assert_eq!(prompt.kind, TrustPromptKind::ConfirmNewServer);
    assert_eq!(prompt.old_server_id, None);
    assert!(prompt.previous_fingerprints.is_empty());
    wait_for_all_ws_closed(&server).await;
    assert_eq!(
        server.connections.load(Ordering::SeqCst),
        1,
        "the fingerprint probe must be the only connection while the prompt is open"
    );
    assert_eq!(server.ws_established.load(Ordering::SeqCst), 1);
    assert_eq!(server.closed.load(Ordering::SeqCst), 1);
    assert!(
        server.records.lock().unwrap().is_empty(),
        "the probe must send no text frames at all before confirmation"
    );
    assert!(
        server.auth_messages().is_empty(),
        "Auth sent before confirmation"
    );
    assert!(!tls::cert_pins_path(&dir).exists());
    assert!(!dir.join("server-pins.json").exists());
    decision_tx.send(false).unwrap();
    let status = wait_until(&connection, Duration::from_secs(5), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert!(status.message.contains("未确认"), "{}", status.message);
    assert!(server.auth_messages().is_empty(), "Auth sent after decline");
    assert_eq!(
        server.connections.load(Ordering::SeqCst),
        1,
        "declining must not open the formal connection"
    );

    // Confirm: Auth may be sent only after the callback returns true.
    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<TrustPrompt>();
    let (decision_tx, decision_rx) = std::sync::mpsc::channel::<bool>();
    let decision_rx = Mutex::new(decision_rx);
    let options = bookmark_options(&tls_bookmark(server.addr), &PLAIN)
        .unwrap()
        .with_confirm_new_servers(true)
        .with_trust_confirm(Arc::new(move |prompt| {
            prompt_tx.send(prompt.clone()).unwrap();
            Ok(decision_rx.lock().unwrap().recv().unwrap())
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, ReconnectPolicy::default())
            .unwrap();
    let _prompt = tokio::time::timeout(Duration::from_secs(5), prompt_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        server.auth_messages().is_empty(),
        "Auth sent before confirmation"
    );
    wait_for_all_ws_closed(&server).await;
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);
    assert_eq!(server.ws_established.load(Ordering::SeqCst), 2);
    assert_eq!(server.closed.load(Ordering::SeqCst), 2);
    decision_tx.send(true).unwrap();
    let status = wait_until(&connection, Duration::from_secs(5), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert!(
        status.message.contains("capture done") || status.message.contains("服务器"),
        "{}",
        status.message
    );
    let auths = server.auth_messages();
    assert_eq!(server.connections.load(Ordering::SeqCst), 3);
    assert_eq!(server.ws_established.load(Ordering::SeqCst), 3);
    assert_eq!(
        auths.len(),
        1,
        "confirmed connection must send exactly one Auth"
    );
    assert_eq!(auths[0]["type"], "auth");
    assert_eq!(auths[0]["audience"], format!("https://{}", server.addr));
    assert!(!server.resumed.lock().unwrap()[0]);
}

#[tokio::test]
async fn confirmation_timeout_declines_without_auth_or_pins_and_ignores_late_acceptance() {
    let uuid = server_id(2);
    let cert = cert_for(2);
    let server = capture_server(cert.clone(), uuid.clone(), &[&rustls::version::TLS13]).await;
    let temp = TempDir::new("confirm-timeout");
    let dir = temp.path().join("client");
    let _identity = Identity::load(&dir, &PLAIN).unwrap();

    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<TrustPrompt>();
    let (decision_tx, decision_rx) = std::sync::mpsc::channel::<bool>();
    let decision_rx = Mutex::new(decision_rx);
    let options = bookmark_options(&tls_bookmark(server.addr), &PLAIN)
        .unwrap()
        .with_confirm_new_servers(true)
        .with_trust_confirm_timeout(Duration::from_millis(250))
        .with_trust_confirm(Arc::new(move |prompt| {
            prompt_tx.send(prompt.clone()).unwrap();
            Ok(decision_rx.lock().unwrap().recv().unwrap())
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, ReconnectPolicy::default())
            .unwrap();
    let prompt = tokio::time::timeout(Duration::from_secs(5), prompt_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt.server_id, uuid);
    assert_eq!(prompt.fingerprint, cert.fingerprint);
    assert_eq!(prompt.kind, TrustPromptKind::ConfirmNewServer);
    wait_for_all_ws_closed(&server).await;
    assert_eq!(
        server.connections.load(Ordering::SeqCst),
        1,
        "the probe is closed before the user prompt"
    );

    let status = wait_until(&connection, Duration::from_secs(5), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert!(
        status.message.contains("等待确认服务器证书指纹超时"),
        "{}",
        status.message
    );
    assert!(status.message.contains("未登录"), "{}", status.message);
    assert!(
        status.message.contains("未发送登录信息"),
        "{}",
        status.message
    );
    assert!(status.message.contains("未保存 pin"), "{}", status.message);
    assert!(status.message.contains("请重新运行"), "{}", status.message);
    assert!(server.auth_messages().is_empty(), "Auth sent after timeout");
    assert_eq!(
        server.connections.load(Ordering::SeqCst),
        1,
        "a timed-out confirmation must not open a formal connection"
    );
    assert!(!tls::cert_pins_path(&dir).exists());
    assert!(!dir.join("server-pins.json").exists());

    // The callback is still blocked on stdin-like input. A late "yes" after
    // the deadline must be ignored: no Auth and no pin writes can follow.
    let _ = decision_tx.send(true);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(server.auth_messages().is_empty());
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
    assert!(!tls::cert_pins_path(&dir).exists());
    assert!(!dir.join("server-pins.json").exists());
}

#[tokio::test]
async fn formal_handshake_after_confirmation_is_pinned_to_the_confirmed_certificate() {
    let uuid = server_id(3);
    let confirmed = cert_material(&format!("urn:ycall:server:{uuid}"), false);
    let replacement = cert_material(&format!("urn:ycall:server:{uuid}"), false);
    assert_ne!(confirmed.fingerprint, replacement.fingerprint);
    let server = capture_server_sequence(
        vec![confirmed.clone(), replacement.clone()],
        uuid.clone(),
        &[&rustls::version::TLS13],
    )
    .await;
    let temp = TempDir::new("confirm-pin");
    let dir = temp.path().join("client");
    let _identity = Identity::load(&dir, &PLAIN).unwrap();

    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<TrustPrompt>();
    let options = bookmark_options(&tls_bookmark(server.addr), &PLAIN)
        .unwrap()
        .with_confirm_new_servers(true)
        .with_trust_confirm(Arc::new(move |prompt| {
            prompt_tx.send(prompt.clone()).unwrap();
            Ok(true)
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, ReconnectPolicy::default())
            .unwrap();
    let prompt = tokio::time::timeout(Duration::from_secs(5), prompt_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt.server_id, uuid);
    assert_eq!(prompt.fingerprint, confirmed.fingerprint);
    assert_eq!(prompt.kind, TrustPromptKind::ConfirmNewServer);
    wait_for_all_ws_closed(&server).await;

    let status = wait_until(&connection, Duration::from_secs(5), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert!(
        status.message.contains("服务器证书指纹已改变"),
        "{}",
        status.message
    );
    assert!(
        status.message.contains(&confirmed.fingerprint),
        "{}",
        status.message
    );
    assert!(
        status.message.contains(&replacement.fingerprint),
        "{}",
        status.message
    );
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);
    assert!(
        server.auth_messages().is_empty(),
        "Auth must not be sent to a certificate that differs from the confirmed pin"
    );
    assert!(!tls::cert_pins_path(&dir).exists());
    assert!(!dir.join("server-pins.json").exists());
}

#[tokio::test]
async fn fingerprint_change_warns_with_full_values_and_preset_cannot_bypass() {
    let uuid = server_id(4);
    let old = cert_for(4);
    let new = cert_for(4);
    assert_ne!(old.fingerprint, new.fingerprint);
    let server = capture_server(new.clone(), uuid.clone(), &[&rustls::version::TLS13]).await;
    let temp = TempDir::new("fp-change-warning");
    let dir = temp.path().join("client");
    let origin = format!("https://{}", server.addr);
    seed_pins(&dir, &origin, &uuid, std::slice::from_ref(&old.fingerprint));
    let pins_before = std::fs::read(dir.join("server-pins.json")).unwrap();
    let certs_before = std::fs::read(tls::cert_pins_path(&dir)).unwrap();

    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<TrustPrompt>();
    let (decision_tx, decision_rx) = std::sync::mpsc::channel::<bool>();
    let decision_rx = Mutex::new(decision_rx);
    let options = bookmark_options(&tls_bookmark(server.addr), &PLAIN)
        .unwrap()
        // Even a preset equal to the new fingerprint cannot replace a warning.
        .with_trust_fingerprint(new.fingerprint.clone())
        .with_trust_confirm(Arc::new(move |prompt| {
            prompt_tx.send(prompt.clone()).unwrap();
            Ok(decision_rx.lock().unwrap().recv().unwrap())
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, ReconnectPolicy::default())
            .unwrap();
    let prompt = tokio::time::timeout(Duration::from_secs(5), prompt_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        prompt.kind,
        TrustPromptKind::IdentityChange(IdentityChangeKind::FingerprintChanged)
    );
    assert_eq!(prompt.server_id, uuid);
    assert_eq!(prompt.fingerprint, new.fingerprint);
    assert_eq!(prompt.previous_fingerprints, vec![old.fingerprint.clone()]);
    assert_eq!(prompt.old_server_id, None);
    assert_eq!(prompt.fingerprint.len(), 43);
    assert_eq!(prompt.previous_fingerprints[0].len(), 43);

    wait_for_all_ws_closed(&server).await;
    assert_eq!(
        server.ws_established.load(Ordering::SeqCst),
        1,
        "only the un-pinned change probe should reach WebSocket"
    );
    assert_eq!(
        server.closed.load(Ordering::SeqCst),
        1,
        "the change probe must be closed before asking"
    );
    assert!(
        server.records.lock().unwrap().is_empty(),
        "the change probe must send no text frames at all before confirmation"
    );
    assert!(
        server.auth_messages().is_empty(),
        "the change probe must not send Auth"
    );
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        pins_before
    );
    assert_eq!(
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
        certs_before
    );

    decision_tx.send(false).unwrap();
    let status = wait_until(&connection, Duration::from_secs(5), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert!(
        status.message.contains("未确认服务器身份变化"),
        "{}",
        status.message
    );
    assert!(server.auth_messages().is_empty(), "Auth sent after decline");
    assert_eq!(server.ws_established.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        pins_before
    );
    assert_eq!(
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
        certs_before
    );
}

#[tokio::test]
async fn uuid_change_warns_with_old_and_new_uuid_and_full_fingerprints() {
    let old_uuid = server_id(6);
    let new_uuid = server_id(7);
    let old = cert_for(6);
    let new = cert_for(7);
    let server = capture_server(new.clone(), new_uuid.clone(), &[&rustls::version::TLS13]).await;
    let temp = TempDir::new("uuid-change-warning");
    let dir = temp.path().join("client");
    let origin = format!("https://{}", server.addr);
    seed_pins(
        &dir,
        &origin,
        &old_uuid,
        std::slice::from_ref(&old.fingerprint),
    );
    let pins_before = std::fs::read(dir.join("server-pins.json")).unwrap();
    let certs_before = std::fs::read(tls::cert_pins_path(&dir)).unwrap();

    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<TrustPrompt>();
    let (decision_tx, decision_rx) = std::sync::mpsc::channel::<bool>();
    let decision_rx = Mutex::new(decision_rx);
    let options = bookmark_options(&tls_bookmark(server.addr), &PLAIN)
        .unwrap()
        .with_trust_confirm(Arc::new(move |prompt| {
            prompt_tx.send(prompt.clone()).unwrap();
            Ok(decision_rx.lock().unwrap().recv().unwrap())
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, ReconnectPolicy::default())
            .unwrap();
    let prompt = tokio::time::timeout(Duration::from_secs(5), prompt_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        prompt.kind,
        TrustPromptKind::IdentityChange(IdentityChangeKind::ServerIdChanged)
    );
    assert_eq!(prompt.server_id, new_uuid);
    assert_eq!(prompt.old_server_id.as_deref(), Some(old_uuid.as_str()));
    assert_eq!(prompt.fingerprint, new.fingerprint);
    assert_eq!(prompt.previous_fingerprints, vec![old.fingerprint.clone()]);
    assert_eq!(prompt.fingerprint.len(), 43);
    assert_eq!(prompt.previous_fingerprints[0].len(), 43);

    wait_for_all_ws_closed(&server).await;
    assert_eq!(server.ws_established.load(Ordering::SeqCst), 1);
    assert_eq!(server.closed.load(Ordering::SeqCst), 1);
    assert!(
        server.records.lock().unwrap().is_empty(),
        "the change probe must send no text frames at all before confirmation"
    );
    assert!(server.auth_messages().is_empty());
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        pins_before
    );
    assert_eq!(
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
        certs_before
    );

    decision_tx.send(false).unwrap();
    let status = wait_until(&connection, Duration::from_secs(5), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert!(
        status.message.contains("未确认服务器身份变化"),
        "{}",
        status.message
    );
    assert!(server.auth_messages().is_empty());
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        pins_before
    );
    assert_eq!(
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
        certs_before
    );
}

#[tokio::test]
async fn manual_change_without_confirm_callback_fails_closed() {
    let uuid = server_id(8);
    let old = cert_for(8);
    let new = cert_for(8);
    assert_ne!(old.fingerprint, new.fingerprint);
    let server = capture_server(new.clone(), uuid.clone(), &[&rustls::version::TLS13]).await;
    let temp = TempDir::new("change-no-callback");
    let dir = temp.path().join("client");
    let origin = format!("https://{}", server.addr);
    seed_pins(&dir, &origin, &uuid, std::slice::from_ref(&old.fingerprint));
    let pins_before = std::fs::read(dir.join("server-pins.json")).unwrap();
    let certs_before = std::fs::read(tls::cert_pins_path(&dir)).unwrap();

    // Even a preset equal to the new fingerprint cannot replace the explicit
    // warning callback; without a callback the change fails closed.
    let options = bookmark_options(&tls_bookmark(server.addr), &PLAIN)
        .unwrap()
        .with_trust_fingerprint(new.fingerprint.clone());
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, ReconnectPolicy::default())
            .unwrap();
    let status = wait_until(&connection, Duration::from_secs(5), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert_eq!(status.phase, "disconnected", "{}", status.message);
    assert!(
        status.message.contains("需要明确确认"),
        "{}",
        status.message
    );
    assert!(
        status.message.contains("未提供确认回调"),
        "{}",
        status.message
    );
    wait_for_all_ws_closed(&server).await;
    assert_eq!(server.ws_established.load(Ordering::SeqCst), 1);
    assert_eq!(server.closed.load(Ordering::SeqCst), 1);
    assert!(server.records.lock().unwrap().is_empty());
    assert!(server.auth_messages().is_empty());
    assert_eq!(
        std::fs::read(dir.join("server-pins.json")).unwrap(),
        pins_before
    );
    assert_eq!(
        std::fs::read(tls::cert_pins_path(&dir)).unwrap(),
        certs_before
    );
}

#[tokio::test]
async fn wrong_san_expired_and_tls12_servers_are_rejected_before_auth() {
    let expected = server_id(1);
    let wrong_cert = cert_for(2);
    let wrong_san = capture_server(
        wrong_cert.clone(),
        expected.clone(),
        &[&rustls::version::TLS13],
    )
    .await;
    let temp = TempDir::new("wrong-san");
    let dir = temp.path().join("client");
    let prompts = Arc::new(AtomicUsize::new(0));
    let prompts_for_cb = prompts.clone();
    let options = bookmark_options(&tls_bookmark(wrong_san.addr), &PLAIN)
        .unwrap()
        .with_trust_confirm(Arc::new(move |_| {
            prompts_for_cb.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, ReconnectPolicy::default())
            .unwrap();
    let status = wait_until(&connection, Duration::from_secs(5), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert!(status.message.contains("SAN UUID"), "{}", status.message);
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
    assert!(wrong_san.auth_messages().is_empty());
    assert!(!tls::cert_pins_path(&dir).exists());

    let expired_cert = cert_material(&format!("urn:ycall:server:{expected}"), true);
    let expired = capture_server(expired_cert, expected.clone(), &[&rustls::version::TLS13]).await;
    let dir = temp.path().join("expired");
    let prompts = Arc::new(AtomicUsize::new(0));
    let prompts_for_cb = prompts.clone();
    let options = bookmark_options(&tls_bookmark(expired.addr), &PLAIN)
        .unwrap()
        .with_trust_confirm(Arc::new(move |_| {
            prompts_for_cb.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, ReconnectPolicy::default())
            .unwrap();
    let status = wait_until(&connection, Duration::from_secs(5), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert!(status.message.contains("过期"), "{}", status.message);
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
    assert!(expired.auth_messages().is_empty());
    assert!(!tls::cert_pins_path(&dir).exists());

    let tls12_cert = cert_for(1);
    let tls12 = capture_server(tls12_cert, expected, &[&rustls::version::TLS12]).await;
    let dir = temp.path().join("tls12");
    let prompts = Arc::new(AtomicUsize::new(0));
    let prompts_for_cb = prompts.clone();
    let options = bookmark_options(&tls_bookmark(tls12.addr), &PLAIN)
        .unwrap()
        .with_trust_confirm(Arc::new(move |_| {
            prompts_for_cb.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }));
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, ReconnectPolicy::default())
            .unwrap();
    let status = wait_until(&connection, Duration::from_secs(5), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
    assert!(tls12.auth_messages().is_empty());
    assert!(!tls::cert_pins_path(&dir).exists());
    assert!(status.phase == "disconnected");
}

#[tokio::test]
async fn presets_are_checked_before_auth_and_client_never_resumes_or_early_datas() {
    let uuid = server_id(1);
    let cert = cert_for(1);
    let server = capture_server(cert.clone(), uuid.clone(), &[&rustls::version::TLS13]).await;
    let temp = TempDir::new("preset");
    let dir = temp.path().join("client");
    let _identity = Identity::load(&dir, &PLAIN).unwrap();

    // Wrong preset: rejected before Auth; no prompt; no pin files.
    let wrong = "A".repeat(43);
    let options = bookmark_options(&tls_bookmark(server.addr), &PLAIN)
        .unwrap()
        .with_trust_fingerprint(wrong.clone());
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, ReconnectPolicy::default())
            .unwrap();
    let status = wait_until(&connection, Duration::from_secs(5), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert!(
        status.message.contains("--trust-fingerprint 不匹配"),
        "{}",
        status.message
    );
    assert!(
        status.message.contains(&cert.fingerprint),
        "{}",
        status.message
    );
    assert!(server.auth_messages().is_empty());
    assert!(!tls::cert_pins_path(&dir).exists());

    // Correct preset: no prompt, Auth sent; the second connection using the
    // same capture server also performs a full handshake (no resumption).
    let options = bookmark_options(&tls_bookmark(server.addr), &PLAIN)
        .unwrap()
        .with_trust_fingerprint(cert.fingerprint.clone());
    let connection =
        Connection::start_with_policy(dir.clone(), options, &PLAIN, ReconnectPolicy::default())
            .unwrap();
    let _ = wait_until(&connection, Duration::from_secs(5), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert!(server.auth_messages().len() == 1);
    let options = bookmark_options(&tls_bookmark(server.addr), &PLAIN)
        .unwrap()
        .with_trust_fingerprint(cert.fingerprint.clone());
    let connection =
        Connection::start_with_policy(dir, options, &PLAIN, ReconnectPolicy::default()).unwrap();
    let _ = wait_until(&connection, Duration::from_secs(5), |s| {
        s.phase == "disconnected"
    })
    .await;
    assert_eq!(server.auth_messages().len(), 2);
    let resumed = server.resumed.lock().unwrap().clone();
    assert!(
        resumed.len() >= 2 && resumed.iter().all(|value| !*value),
        "{resumed:?}"
    );

    // The production config explicitly disables early data and offers only
    // TLS 1.3 / http1.1; no system roots are involved because PinVerifier is used.
    let observation = Arc::new(Mutex::new(TlsObservation::default()));
    let config = client_config(BTreeMap::new(), None, observation).unwrap();
    assert!(!config.enable_early_data);
    assert_eq!(config.alpn_protocols, vec![b"http/1.1".to_vec()]);
}
