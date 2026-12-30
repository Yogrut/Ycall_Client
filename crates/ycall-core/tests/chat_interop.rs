//! Real temporary-server interop tests for the chat/attachment core.
//!
//! Run with a v17 `ycall-server` binary:
//! `YCALL_SERVER_BIN=/path/to/ycall-server cargo test -p ycall-core --test chat_interop -- --ignored --test-threads=1`
//! Without `YCALL_SERVER_BIN`, a sibling `Ycall_Server/target/debug/ycall-server`
//! build is used when present; otherwise each test prints a skip message.
//! All data is synthetic and lives in temporary directories.
#![allow(clippy::type_complexity)]

use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{
    net::{TcpListener, TcpStream, UdpSocket},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use ycall_core::{
    Bookmark, ChatError, ChatHandle, ChatScope, Connection, Identity, KeyProtection,
    ReconnectPolicy, Status, bookmark_options,
    chat::{AttachmentUpload, ChatOptions, DownloadTarget},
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
            "ycall-chat-interop-{tag}-{}-{nanos}",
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
            "YCALL_SERVER_BIN does not point to a built v17 ycall-server executable"
        );
        return Some(path);
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let name = if cfg!(windows) {
        "ycall-server.exe"
    } else {
        "ycall-server"
    };
    // crates/ycall-core -> repository root -> sibling Ycall_Server.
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
    _root: TempDir,
    admin: TempDir,
    database: PathBuf,
    tls_port: u16,
    media_port: u16,
    extra_env: Vec<(String, String)>,
    child: Option<Child>,
}

impl Server {
    fn start(tag: &str, extra_env: &[(&str, &str)]) -> Option<Self> {
        let binary = server_binary()?;
        let root = TempDir::new(tag);
        let admin = TempDir::new(&format!("{tag}-admin"));
        let tls_port = free_tcp_port();
        let media_port = free_udp_port();
        let database = root.path().join("ycall.sqlite3");
        let extra_env: Vec<(String, String)> = extra_env
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        let mut server = Self {
            binary,
            _root: root,
            admin,
            database,
            tls_port,
            media_port,
            extra_env,
            child: None,
        };
        // Bind the temporary admin identity before first serve so admin-only
        // attachment/server-broadcast paths can be exercised.
        let admin_identity = Identity::load(server.admin.path(), &PLAIN).unwrap();
        let output = Command::new(&server.binary)
            .arg("init-admin")
            .arg(&admin_identity.public)
            .envs(server.env())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .expect("run temp server init-admin");
        assert!(
            output.status.success(),
            "init-admin failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        server.spawn();
        Some(server)
    }

    fn env(&self) -> Vec<(String, String)> {
        let mut env = vec![
            ("YCALL_BIND".into(), format!("127.0.0.1:{}", self.tls_port)),
            ("YCALL_DATABASE".into(), self.database.display().to_string()),
            (
                "YCALL_ALLOWED_ORIGINS".into(),
                format!("https://127.0.0.1:{}", self.tls_port),
            ),
            (
                "YCALL_SERVER_ORIGINS".into(),
                format!("https://127.0.0.1:{}", self.tls_port),
            ),
            ("YCALL_MEDIA_BIND".into(), "127.0.0.1".into()),
            ("YCALL_MEDIA_PORT".into(), self.media_port.to_string()),
            ("YCALL_STATS_INTERVAL_MS".into(), "0".into()),
            ("RUST_LOG".into(), "ycall_server=error".into()),
        ];
        env.extend(self.extra_env.iter().cloned());
        env
    }

    fn spawn(&mut self) {
        let child = Command::new(&self.binary)
            .envs(self.env())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn temp ycall-server");
        self.child = Some(child);
        self.wait_ready();
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let address: std::net::SocketAddr =
                format!("127.0.0.1:{}", self.tls_port).parse().unwrap();
            let cert =
                std::fs::read_to_string(format!("{}.tls/server.crt", self.database.display()))
                    .ok()
                    .and_then(|pem| ycall_core::tls::certificate_info_from_pem(&pem).ok());
            let listening =
                TcpStream::connect_timeout(&address, Duration::from_millis(150)).is_ok();
            if cert.is_some() && listening {
                return;
            }
            if let Some(child) = self.child.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                panic!("temp ycall-server exited before ready: {status}");
            }
            assert!(
                Instant::now() < deadline,
                "temp ycall-server did not become ready"
            );
            std::thread::sleep(Duration::from_millis(60));
        }
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn address(&self) -> String {
        format!("127.0.0.1:{}", self.tls_port)
    }

    fn object_count(&self) -> usize {
        let root = format!("{}.files", self.database.display());
        std::fs::read_dir(root)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_name() != ".lock")
                    .count()
            })
            .unwrap_or(0)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

fn fast_policy() -> ReconnectPolicy {
    ReconnectPolicy {
        enabled: true,
        initial_delay_ms: 100,
        max_delay_ms: 300,
        total_timeout_ms: 12_000,
        jitter_percent: 0,
        control_ping_ms: 100,
        control_timeout_ms: 600,
        media_unstable_ms: 300,
        media_timeout_ms: 1_000,
    }
}

fn slow_policy() -> ReconnectPolicy {
    ReconnectPolicy {
        enabled: true,
        initial_delay_ms: 2_500,
        max_delay_ms: 2_500,
        total_timeout_ms: 15_000,
        jitter_percent: 0,
        control_ping_ms: 100,
        control_timeout_ms: 600,
        media_unstable_ms: 300,
        media_timeout_ms: 1_000,
    }
}

struct Client {
    connection: Connection,
    chat: ChatHandle,
    _dir: TempDir,
}

impl Client {
    fn connect(server: &Server, tag: &str) -> Self {
        Self::connect_with(server, tag, ChatOptions::recommended())
    }

    fn connect_with(server: &Server, tag: &str, chat_options: ChatOptions) -> Self {
        Self::connect_full(server, tag, fast_policy(), chat_options)
    }

    fn connect_full(
        server: &Server,
        tag: &str,
        policy: ReconnectPolicy,
        chat_options: ChatOptions,
    ) -> Self {
        let dir = TempDir::new(tag);
        let bookmark = Bookmark {
            address: server.address(),
            nickname: format!("{tag}-nick"),
            ..Bookmark::default()
        };
        let options = bookmark_options(&bookmark, &PLAIN).unwrap();
        let connection =
            Connection::start_with_policy(dir.path().to_owned(), options, &PLAIN, policy).unwrap();
        let chat = connection.chat_with_options(chat_options);
        let client = Self {
            connection,
            chat,
            _dir: dir,
        };
        client.wait_connected(1);
        client
    }

    fn connect_admin(server: &Server) -> Self {
        let bookmark = Bookmark {
            address: server.address(),
            nickname: "admin-nick".into(),
            ..Bookmark::default()
        };
        let options = bookmark_options(&bookmark, &PLAIN).unwrap();
        let connection = Connection::start_with_policy(
            server.admin.path().to_owned(),
            options,
            &PLAIN,
            fast_policy(),
        )
        .unwrap();
        let chat = connection.chat_with_options(ChatOptions::recommended());
        let client = Self {
            connection,
            chat,
            _dir: TempDir::new("unused-admin-slot"),
        };
        client.wait_connected(1);
        client
    }

    fn status(&self) -> Status {
        self.connection
            .status_since(0)
            .unwrap_or_else(|| panic!("connection status unavailable"))
    }

    fn wait_connected(&self, min_generation: u64) -> Status {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let Some(status) = self.connection.status_since(0) else {
                assert!(Instant::now() < deadline, "connect timeout");
                std::thread::sleep(Duration::from_millis(30));
                continue;
            };
            if status.phase == "connected"
                && status.snapshot.is_some()
                && status.generation >= min_generation
            {
                return status;
            }
            if status.phase == "disconnected" {
                panic!("connection ended: {}", status.message);
            }
            assert!(
                Instant::now() < deadline,
                "connect timeout: {} ({})",
                status.message,
                status.phase
            );
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn wait_reconnected(&self, old_generation: u64) -> Status {
        self.wait_connected(old_generation + 1)
    }

    async fn wait_history(&self, scope: ChatScope) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.chat.wait_loaded(scope).await {
                Ok(()) => return,
                Err(ChatError::Busy(_)) => {
                    assert!(Instant::now() < deadline, "history wait timeout");
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
                Err(error) => panic!("history failed: {error}"),
            }
        }
    }

    fn channel(&self) -> String {
        self.status().channel_id().to_owned()
    }
}

const TINY_PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
fn tiny_png() -> Vec<u8> {
    STANDARD.decode(TINY_PNG_BASE64).unwrap()
}

#[tokio::test]
#[ignore]
async fn chat_interop_send_history_and_attachment_download() {
    let Some(server) = Server::start("basic", &[]) else {
        eprintln!("skipping real chat interop: no v17 ycall-server binary");
        return;
    };
    let admin = Client::connect_admin(&server);
    let guest = Client::connect(&server, "guest");
    assert_eq!(admin.channel(), "lobby");
    assert_eq!(guest.channel(), "lobby");
    admin.wait_history(ChatScope::Channel).await;
    admin.wait_history(ChatScope::Server).await;
    guest.wait_history(ChatScope::Channel).await;
    let admin_data_before = snapshot_data_dir(server.admin.path());
    let guest_data_before = snapshot_data_dir(guest._dir.path());

    let receipt = admin
        .chat
        .send_channel_text("hello from admin")
        .await
        .unwrap();
    assert!(receipt.seq.is_some());
    let server_receipt = admin
        .chat
        .send_server_text("server broadcast")
        .await
        .unwrap();
    assert!(server_receipt.seq.is_some());

    // Guest receives live events; check both streams eventually contain them.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = guest.chat.snapshot();
        let channel_ok = snapshot
            .channel
            .messages
            .iter()
            .any(|message| message.text == "hello from admin");
        let server_ok = snapshot
            .server
            .messages
            .iter()
            .any(|message| message.text == "server broadcast");
        if channel_ok && server_ok {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "live events did not arrive; snapshot={snapshot:?}"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    // Upload with limits precheck, then fetch thumbnail/preview/original.
    let png = tiny_png();
    let handle = admin
        .chat
        .upload_attachment(AttachmentUpload::from_bytes("pixel.png", png.clone()))
        .await
        .unwrap();
    let uploaded = handle.finish().await.unwrap();
    assert_eq!(uploaded.channel, "lobby");
    assert_eq!(uploaded.info.kind, Some(ycall_core::AttachmentKind::Image));
    assert_eq!(uploaded.info.mime.as_deref(), Some("image/png"));
    assert_eq!(
        (uploaded.info.width, uploaded.info.height),
        (Some(1), Some(1))
    );
    assert!(uploaded.info.thumbnail.is_some());
    assert_eq!(handle.progress().phase, ycall_core::TransferPhase::Done);

    let published = admin
        .chat
        .publish_attachment(&uploaded.channel, &uploaded.info.id, "caption")
        .await
        .unwrap();
    assert!(published.seq.is_some());
    let history = admin.chat.snapshot();
    let history_message = history
        .channel
        .messages
        .iter()
        .find(|message| {
            message
                .attachment
                .as_ref()
                .is_some_and(|a| a.id == uploaded.info.id)
        })
        .expect("attachment message in history");
    assert_eq!(history_message.text, "caption");
    assert_eq!(history_message.attachment.as_ref().unwrap(), &uploaded.info);

    let thumbnail = admin
        .chat
        .fetch_thumbnail("lobby", &uploaded.info.id)
        .await
        .unwrap();
    let preview = admin
        .chat
        .fetch_preview("lobby", &uploaded.info.id)
        .await
        .unwrap();
    assert_eq!(thumbnail.bytes, preview.bytes);
    assert!(!thumbnail.bytes.is_empty());
    assert!(
        !thumbnail.bytes.eq(&png),
        "preview should be a thumbnail, not original bytes"
    );

    let download_dir = TempDir::new("download");
    let target = download_dir.path().join("saved.png");
    let download = admin
        .chat
        .download_attachment("lobby", &uploaded.info.id, DownloadTarget::new(&target))
        .await
        .unwrap();
    let saved = download.finish().await.unwrap();
    assert_eq!(saved.path, target);
    assert_eq!(std::fs::read(&target).unwrap(), png);
    assert_eq!(download.progress().phase, ycall_core::TransferPhase::Done);
    assert_eq!(saved.size, png.len() as u64);

    // Existing files are protected unless overwrite was explicitly requested.
    let refused = match admin
        .chat
        .download_attachment("lobby", &uploaded.info.id, DownloadTarget::new(&target))
        .await
    {
        Ok(handle) => handle.finish().await.unwrap_err(),
        Err(error) => error,
    };
    assert!(
        matches!(&refused, ChatError::Io(message) if message.contains("目标文件已存在")),
        "expected overwrite protection, got {refused:?}"
    );
    assert_eq!(std::fs::read(&target).unwrap(), png);
    let overwrite = admin
        .chat
        .download_attachment(
            "lobby",
            &uploaded.info.id,
            DownloadTarget::overwrite(&target),
        )
        .await
        .unwrap();
    let overwritten = overwrite.finish().await.unwrap();
    assert_eq!(overwritten.path, target);
    assert_eq!(overwritten.size, png.len() as u64);
    assert_eq!(std::fs::read(&target).unwrap(), png);

    // Non-image attachments have no preview; the client rejects locally.
    let note = admin
        .chat
        .upload_attachment(AttachmentUpload::from_bytes(
            "note.txt",
            b"plain attachment".to_vec(),
        ))
        .await
        .unwrap()
        .finish()
        .await
        .unwrap();
    assert_eq!(note.info.kind, Some(ycall_core::AttachmentKind::File));
    let no_preview = admin
        .chat
        .fetch_image("lobby", &note.info)
        .await
        .unwrap_err();
    assert!(
        matches!(no_preview, ChatError::UnsupportedPreview),
        "expected UnsupportedPreview, got {no_preview:?}"
    );

    // Full history reflects persisted messages; after reconnect/restart the
    // same messages are still returned by a fresh client.
    let reader = Client::connect(&server, "reader");
    reader.wait_history(ChatScope::Channel).await;
    reader.wait_history(ChatScope::Server).await;
    let snapshot = reader.chat.snapshot();
    assert!(
        snapshot
            .channel
            .messages
            .iter()
            .any(|message| message.text == "hello from admin")
    );
    assert!(snapshot.channel.messages.iter().any(|message| {
        message.text == "caption"
            && message
                .attachment
                .as_ref()
                .is_some_and(|a| a.id == uploaded.info.id)
    }));
    assert!(
        snapshot
            .server
            .messages
            .iter()
            .any(|message| message.text == "server broadcast")
    );
    assert_eq!(
        snapshot_data_dir(server.admin.path()),
        admin_data_before,
        "chat operations must not modify settings/pins/identity files"
    );
    assert_eq!(
        snapshot_data_dir(guest._dir.path()),
        guest_data_before,
        "chat operations must not modify settings/pins/identity files"
    );
    let _ = guest;
    let _ = admin;
}

async fn send_burst_aware(client: &Client, texts: impl IntoIterator<Item = String>) {
    for text in texts {
        let mut attempts = 0;
        loop {
            match client.chat.send_channel_text(&text).await {
                Ok(_) => break,
                Err(ChatError::RateLimited(_)) if attempts < 6 => {
                    attempts += 1;
                    tokio::time::sleep(Duration::from_millis(550)).await;
                }
                Err(error) => panic!("send failed: {error}"),
            }
        }
    }
}

#[tokio::test]
#[ignore]
async fn chat_interop_history_pagination_default_and_max_page() {
    let Some(server) = Server::start("pagination", &[]) else {
        eprintln!("skipping real chat interop: no v17 ycall-server binary");
        return;
    };
    let mut senders = Vec::new();
    for index in 0..8 {
        senders.push(Client::connect(&server, &format!("sender{index}")));
    }
    let mut tasks = Vec::new();
    for (index, client) in senders.into_iter().enumerate() {
        tasks.push(tokio::spawn(async move {
            let texts = (0..14).map(|n| format!("page-{index:02}-{n:02}"));
            send_burst_aware(&client, texts).await;
            client
        }));
    }
    for task in tasks {
        let _ = task.await.unwrap();
    }

    // Maximum page size (100): 100 + 12, no duplicates, oldest cursor clears.
    let reader100 = Client::connect_with(
        &server,
        "reader100",
        ChatOptions {
            page_limit: 100,
            catch_up_max_pages: 20,
        },
    );
    reader100.wait_history(ChatScope::Channel).await;
    let first = reader100.chat.snapshot();
    assert_eq!(first.channel.messages.len(), 100);
    assert!(first.channel.has_older);
    let second = reader100.chat.load_older(ChatScope::Channel).await.unwrap();
    assert_eq!(second.added.len(), 12);
    assert!(!second.has_older);
    assert!(
        reader100
            .chat
            .load_older(ChatScope::Channel)
            .await
            .unwrap()
            .added
            .is_empty()
    );
    let all = reader100.chat.snapshot().channel.messages.to_vec();
    assert_eq!(all.len(), 112);
    verify_timeline(&all, 112);

    // Default page size (50): 50 + 50 + 12.
    let reader50 = Client::connect(&server, "reader50");
    reader50.wait_history(ChatScope::Channel).await;
    assert_eq!(reader50.chat.snapshot().channel.messages.len(), 50);
    let page2 = reader50.chat.load_older(ChatScope::Channel).await.unwrap();
    assert_eq!(page2.added.len(), 50);
    let page3 = reader50.chat.load_older(ChatScope::Channel).await.unwrap();
    assert_eq!(page3.added.len(), 12);
    assert!(!page3.has_older);
    let all50 = reader50.chat.snapshot().channel.messages.to_vec();
    assert_eq!(all50.len(), 112);
    verify_timeline(&all50, 112);
}

fn verify_timeline(messages: &[ycall_core::ChatMessage], expected: usize) {
    assert_eq!(messages.len(), expected);
    let mut seqs = std::collections::HashSet::new();
    let mut last_key: Option<(i64, i64)> = None;
    for message in messages {
        let seq = message.seq.expect("server message seq");
        let created_at = message.created_at.expect("server message time");
        assert!(seqs.insert(seq), "duplicate seq {seq}");
        let key = (created_at, seq);
        if let Some(previous) = last_key {
            assert!(
                previous <= key,
                "timeline out of order: {previous:?} > {key:?}"
            );
        }
        last_key = Some(key);
    }
    assert_eq!(seqs.len(), expected);
}

#[tokio::test]
#[ignore]
async fn chat_interop_history_byte_budget_advances_cursor() {
    let Some(server) = Server::start("budget", &[]) else {
        eprintln!("skipping real chat interop: no v17 ycall-server binary");
        return;
    };
    let sender_a = Client::connect(&server, "budget-a");
    let sender_b = Client::connect(&server, "budget-b");
    let texts_a: Vec<String> = (0..8)
        .map(|n| format!("budget-a-{n:02}-{}", "x".repeat(3480)))
        .collect();
    let texts_b: Vec<String> = (0..8)
        .map(|n| format!("budget-b-{n:02}-{}", "y".repeat(3480)))
        .collect();
    let (ra, rb) = tokio::join!(
        async {
            let client = sender_a;
            send_burst_aware(&client, texts_a).await;
            client
        },
        async {
            let client = sender_b;
            send_burst_aware(&client, texts_b).await;
            client
        }
    );
    let _ = (ra, rb);
    let reader = Client::connect_with(
        &server,
        "budget-reader",
        ChatOptions {
            page_limit: 100,
            catch_up_max_pages: 20,
        },
    );
    reader.wait_history(ChatScope::Channel).await;
    let first = reader.chat.snapshot();
    assert!(
        first.channel.messages.len() < 16,
        "48 KiB budget must truncate 16 large messages: got {}",
        first.channel.messages.len()
    );
    assert!(!first.channel.messages.is_empty());
    assert!(first.channel.has_older);
    let mut pages = 1;
    while reader.chat.snapshot().channel.has_older {
        let page = reader.chat.load_older(ChatScope::Channel).await.unwrap();
        assert!(!page.added.is_empty());
        pages += 1;
        assert!(pages < 10, "unexpectedly many budget pages");
    }
    let all = reader.chat.snapshot().channel.messages.to_vec();
    assert_eq!(all.len(), 16);
    verify_timeline(&all, 16);
    assert!(
        all.iter()
            .any(|message| message.text.starts_with("budget-a-"))
    );
    assert!(
        all.iter()
            .any(|message| message.text.starts_with("budget-b-"))
    );
}

fn channel_texts(snapshot: &ycall_core::ChatSnapshot) -> Vec<String> {
    snapshot
        .channel
        .messages
        .iter()
        .map(|message| message.text.clone())
        .collect()
}

fn snapshot_data_dir(path: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(path)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.path().is_file())
                .map(|entry| {
                    (
                        entry.file_name().to_string_lossy().into_owned(),
                        std::fs::read(entry.path()).unwrap(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

async fn wait_until_text(client: &Client, text: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if channel_texts(&client.chat.snapshot())
            .iter()
            .any(|value| value == text)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {text:?}; snapshot={:?}",
            client.chat.snapshot()
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

#[tokio::test]
#[ignore]
async fn chat_interop_reconnect_catch_up_fills_missed_messages_without_duplicates() {
    let Some(mut server) = Server::start("reconnect", &[]) else {
        eprintln!("skipping real chat interop: no v17 ycall-server binary");
        return;
    };
    // A deliberately reconnects slowly; B reconnects immediately and sends
    // messages while A is still offline.
    let a = Client::connect_full(
        &server,
        "reconn-a",
        slow_policy(),
        ChatOptions::recommended(),
    );
    let b = Client::connect(&server, "reconn-b");
    a.wait_history(ChatScope::Channel).await;

    b.chat.send_channel_text("before-outage").await.unwrap();
    wait_until_text(&a, "before-outage", Duration::from_secs(5)).await;
    let a_generation = a.status().generation;
    let b_generation = b.status().generation;
    assert_eq!(a_generation, 1);
    assert_eq!(b_generation, 1);

    server.stop();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if a.status().phase != "connected" && b.status().phase != "connected" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "clients did not notice server stop"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    // Restart while A is still in its long reconnect backoff.
    tokio::time::sleep(Duration::from_millis(650)).await;
    server.spawn();
    let _ = b.wait_reconnected(b_generation);
    for index in 1..=3 {
        b.chat
            .send_channel_text(&format!("missed-{index}"))
            .await
            .unwrap();
    }
    assert_ne!(
        a.status().phase,
        "connected",
        "A should still be offline while B sends the missed messages"
    );

    let _ = a.wait_reconnected(a_generation);
    a.wait_history(ChatScope::Channel).await;
    wait_until_text(&a, "missed-3", Duration::from_secs(8)).await;
    let snapshot = a.chat.snapshot();
    assert!(!snapshot.channel.catch_up_truncated);
    assert!(!snapshot.channel.gap_warning);
    assert!(snapshot.channel.last_error.is_none());
    let texts = channel_texts(&snapshot);
    let expected = ["before-outage", "missed-1", "missed-2", "missed-3"];
    let positions: Vec<usize> = expected
        .iter()
        .map(|text| texts.iter().position(|value| value == text).unwrap())
        .collect();
    assert!(
        positions.windows(2).all(|pair| pair[0] < pair[1]),
        "catch-up order is wrong: {texts:?}"
    );
    for text in expected {
        assert_eq!(
            texts.iter().filter(|value| *value == text).count(),
            1,
            "duplicate message after catch-up: {text}"
        );
    }
    verify_timeline(&snapshot.channel.messages, 4);

    // A live message after catch-up continues normally and is deduped.
    b.chat.send_channel_text("after-catchup").await.unwrap();
    wait_until_text(&a, "after-catchup", Duration::from_secs(5)).await;
    let snapshot = a.chat.snapshot();
    assert_eq!(
        channel_texts(&snapshot)
            .iter()
            .filter(|value| *value == "after-catchup")
            .count(),
        1
    );
    assert_eq!(snapshot.channel.messages.len(), 5);
    verify_timeline(&snapshot.channel.messages, 5);
}

#[tokio::test]
#[ignore]
async fn chat_interop_permissions_rate_limit_and_corrupt_image() {
    let Some(server) = Server::start("permissions", &[]) else {
        eprintln!("skipping real chat interop: no v17 ycall-server binary");
        return;
    };
    let guest = Client::connect(&server, "perm-guest");
    guest.wait_history(ChatScope::Channel).await;

    // Default guest has Text/ReadMessages but no ServerText/AttachFiles.
    for index in 0..5 {
        guest
            .chat
            .send_channel_text(&format!("burst-{index}"))
            .await
            .unwrap();
    }
    let limited = guest.chat.send_channel_text("burst-5").await.unwrap_err();
    assert!(
        matches!(limited, ChatError::RateLimited(_)),
        "expected rate limit, got {limited:?}"
    );
    assert!(limited.to_string().contains("频繁"), "{limited}");
    assert_eq!(
        guest.status().phase,
        "connected",
        "rate limit must not drop connection"
    );
    tokio::time::sleep(Duration::from_millis(650)).await;
    guest
        .chat
        .send_channel_text("burst-after-wait")
        .await
        .unwrap();

    let server_text_error = guest.chat.send_server_text("nope").await.unwrap_err();
    assert!(
        matches!(server_text_error, ChatError::Permission(_)),
        "server broadcast should be denied: {server_text_error:?}"
    );
    assert!(server_text_error.to_string().contains("权限"));
    let upload_error = match guest
        .chat
        .upload_attachment(AttachmentUpload::from_bytes("denied.txt", b"x".to_vec()))
        .await
    {
        Ok(_) => panic!("attachment upload should have been denied"),
        Err(error) => error,
    };
    assert!(
        matches!(upload_error, ChatError::Permission(_)),
        "attachment upload should be denied: {upload_error:?}"
    );
    assert!(upload_error.to_string().contains("附件"));
    assert!(matches!(
        guest.chat.attachment_limits().await,
        Err(ChatError::Permission(_))
    ));
    assert!(matches!(
        guest
            .chat
            .publish_attachment("lobby", "fake-id", "caption")
            .await,
        Err(ChatError::Permission(_))
    ));

    // Admin (ALL) uploads a corrupt JPEG: server image analysis rejects it with
    // HTTP 422 and the client exposes a readable Chinese image/attachment hint.
    let admin = Client::connect_admin(&server);
    admin.wait_history(ChatScope::Channel).await;
    let objects_before = server.object_count();
    let broken = vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0x00,
    ];
    let handle = admin
        .chat
        .upload_attachment(AttachmentUpload::from_bytes("broken.jpg", broken))
        .await
        .unwrap();
    let error = handle.finish().await.unwrap_err();
    assert!(
        matches!(error, ChatError::InvalidImage(_)),
        "expected invalid image, got {error:?}"
    );
    assert!(error.to_string().contains("请上传到频道文件"), "{error}");
    assert_eq!(handle.progress().phase, ycall_core::TransferPhase::Failed);
    assert_eq!(
        server.object_count(),
        objects_before,
        "rejected image leaves no object"
    );
    assert!(
        !admin
            .chat
            .snapshot()
            .channel
            .messages
            .iter()
            .any(|message| message.attachment.is_some())
    );
}

#[tokio::test]
#[ignore]
async fn chat_interop_attachment_limit_precheck_and_exact_limit() {
    let Some(server) = Server::start("limit", &[("YCALL_CHAT_ATTACHMENT_MAX_BYTES", "1024")])
    else {
        eprintln!("skipping real chat interop: no v17 ycall-server binary");
        return;
    };
    let admin = Client::connect_admin(&server);
    admin.wait_history(ChatScope::Channel).await;
    let limits = admin.chat.attachment_limits().await.unwrap();
    assert_eq!(limits.max_bytes, 1024);
    assert_eq!(limits.upload_bps, 0);
    assert_eq!(limits.download_bps, 0);

    let objects_before = server.object_count();
    let handle = admin
        .chat
        .upload_attachment(AttachmentUpload::from_bytes("too-big.bin", vec![7u8; 1025]))
        .await
        .unwrap();
    let error = handle.finish().await.unwrap_err();
    assert!(
        matches!(
            error,
            ChatError::AttachmentTooLarge {
                limit: 1024,
                actual: 1025,
                ..
            }
        ),
        "expected local limit precheck, got {error:?}"
    );
    assert!(error.to_string().contains("请上传到频道文件"), "{error}");
    assert_eq!(handle.progress().phase, ycall_core::TransferPhase::Failed);
    assert_eq!(
        server.object_count(),
        objects_before,
        "oversized upload must not reach the server object store"
    );

    let exact = admin
        .chat
        .upload_attachment(AttachmentUpload::from_bytes("exact.bin", vec![7u8; 1024]))
        .await
        .unwrap();
    let uploaded = exact.finish().await.unwrap();
    assert_eq!(uploaded.info.size, 1024);
    assert_eq!(uploaded.info.kind, Some(ycall_core::AttachmentKind::File));
    assert_eq!(server.object_count(), objects_before + 1);
    assert_eq!(exact.progress().phase, ycall_core::TransferPhase::Done);
}
