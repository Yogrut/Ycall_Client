//! Deterministic, non-network chat tests against a plain loopback WebSocket.
//! They cover the old-server (`chat_history` missing/false) degradation path,
//! history permission denial and session-token-at-rest behaviour without
//! needing a v17 server binary.
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};
use tokio_tungstenite::{accept_async, tungstenite::Message};
use ycall_core::{
    AttachmentUpload, Bookmark, ChatError, ChatHandle, ChatOptions, ChatScope, ChatSnapshot,
    Connection, DownloadTarget, KeyProtection, ReconnectPolicy, Status, TimelineStatus,
    bookmark_options,
};

const MOCK_SESSION_TOKEN: &str = "mock-session-token-must-stay-in-memory";
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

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
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "ycall-chat-mock-{tag}-{}-{nanos}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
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

#[derive(Clone, Copy)]
struct MockConfig {
    history: bool,
    include_history_flag: bool,
    admin: bool,
    channel_caps: &'static [&'static str],
    deny_history: bool,
}

impl MockConfig {
    fn legacy(include_history_flag: bool) -> Self {
        Self {
            history: false,
            include_history_flag,
            admin: true,
            channel_caps: &[],
            deny_history: false,
        }
    }

    fn denied_history() -> Self {
        Self {
            history: true,
            include_history_flag: true,
            admin: false,
            channel_caps: &["view_channel", "read_messages", "text"],
            deny_history: true,
        }
    }
}

struct MockServer {
    address: String,
    commands: mpsc::UnboundedReceiver<Value>,
    control: mpsc::UnboundedSender<Value>,
    task: JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn mock_snapshot(uid: &str, config: MockConfig) -> Value {
    let channel_caps: Vec<&str> = config.channel_caps.to_vec();
    let access_channels = if config.admin {
        json!([])
    } else {
        json!([{"channel": "lobby", "capabilities": channel_caps}])
    };
    json!({
        "access": {
            "admin": config.admin,
            "server": [],
            "channels": access_channels,
        },
        "channels": [{"id": "lobby", "name": "Lobby", "kind": "text"}],
        "members": [{
            "uid": uid,
            "nickname": "tester",
            "channel": "lobby",
            "permissions": {"text": true, "attach_files": true},
        }],
    })
}

async fn send_json(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    value: Value,
) {
    let _ = ws.send(Message::Text(value.to_string().into())).await;
}

async fn send_ok_result(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    command: &Value,
) {
    if let Some(request) = command.get("request") {
        send_json(
            ws,
            json!({"type": "result", "request": request, "ok": true}),
        )
        .await;
    }
}

impl MockServer {
    async fn start(_tag: &str, config: MockConfig) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (command_tx, commands) = mpsc::unbounded_channel();
        let (control, mut control_rx) = mpsc::unbounded_channel::<Value>();
        let task = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = accept_async(stream).await else {
                return;
            };
            let nonce = STANDARD.encode([0x5au8; 32]);
            let mut challenge = json!({
                "type": "challenge",
                "version": 1,
                "server": "mock-server",
                "nonce": nonce,
                "password_required": false,
                "channel_password_required": false,
                "reconnect": true,
            });
            if config.include_history_flag {
                challenge["chat_history"] = json!(config.history);
            }
            send_json(&mut ws, challenge).await;

            let auth = loop {
                match ws.next().await {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(value) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        if value["type"] == "auth" {
                            break value;
                        }
                    }
                    Some(Ok(Message::Ping(_))) => {}
                    _ => return,
                }
            };
            let public = auth["public_key"].as_str().unwrap_or("");
            let Ok(public_bytes) = STANDARD.decode(public) else {
                return;
            };
            let uid = URL_SAFE_NO_PAD.encode(Sha256::digest(&public_bytes));
            let mut welcome = json!({
                "type": "welcome",
                "uid": uid,
                "server": "mock-server",
                "snapshot": mock_snapshot(&uid, config),
            });
            if config.history {
                welcome["session"] = json!(MOCK_SESSION_TOKEN);
            }
            send_json(&mut ws, welcome).await;

            let mut next_seq = 1i64;
            loop {
                tokio::select! {
                    inbound = ws.next() => {
                        let Some(Ok(Message::Text(text))) = inbound else {
                            break;
                        };
                        let Ok(value) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        let _ = command_tx.send(value.clone());
                        match value["type"].as_str() {
                            Some("ping") => {
                                send_json(&mut ws, json!({"type": "pong"})).await;
                            }
                            Some("history") => {
                                let request = value["request"].clone();
                                if config.deny_history {
                                    send_json(
                                        &mut ws,
                                        json!({
                                            "type": "result",
                                            "request": request,
                                            "ok": false,
                                            "message": "没有读取此频道消息的权限",
                                        }),
                                    )
                                    .await;
                                } else if value["scope"] == "server" {
                                    send_json(
                                        &mut ws,
                                        json!({
                                            "type": "history",
                                            "request": request,
                                            "scope": "server",
                                            "messages": [],
                                            "next": null,
                                        }),
                                    )
                                    .await;
                                } else {
                                    send_json(
                                        &mut ws,
                                        json!({
                                            "type": "history",
                                            "request": request,
                                            "scope": "channel",
                                            "channel": "lobby",
                                            "messages": [],
                                            "next": null,
                                        }),
                                    )
                                    .await;
                                }
                            }
                            Some("text") => {
                                let server_scope = value["scope"] == "server";
                                let text = value["text"].as_str().unwrap_or("");
                                let request = value["request"].clone();
                                let mut event = if server_scope {
                                    json!({
                                        "type": "server_text",
                                        "uid": uid,
                                        "nickname": "tester",
                                        "text": text,
                                    })
                                } else {
                                    json!({
                                        "type": "text",
                                        "channel": "lobby",
                                        "uid": uid,
                                        "nickname": "tester",
                                        "text": text,
                                    })
                                };
                                // Old servers have no seq/created_at in live
                                // events; still deliver the message.
                                if config.history {
                                    event["seq"] = json!(next_seq);
                                    event["created_at"] = json!(1_800_000_000_000i64 + next_seq);
                                    next_seq += 1;
                                }
                                send_json(&mut ws, event).await;
                                send_json(
                                    &mut ws,
                                    json!({"type": "result", "request": request, "ok": true}),
                                )
                                .await;
                            }
                            Some("controls") => {
                                send_ok_result(&mut ws, &value).await;
                            }
                            _ => {
                                send_ok_result(&mut ws, &value).await;
                            }
                        }
                    }
                    injected = control_rx.recv() => {
                        match injected {
                            Some(value) => send_json(&mut ws, value).await,
                            None => break,
                        }
                    }
                }
            }
        });
        Self {
            address,
            commands,
            control,
            task,
        }
    }
}

fn fast_policy() -> ReconnectPolicy {
    ReconnectPolicy {
        enabled: true,
        initial_delay_ms: 100,
        max_delay_ms: 300,
        total_timeout_ms: 10_000,
        jitter_percent: 0,
        control_ping_ms: 100,
        control_timeout_ms: 1_500,
        media_unstable_ms: 300,
        media_timeout_ms: 1_000,
    }
}

struct TestClient {
    connection: Connection,
    chat: ChatHandle,
    dir: TempDir,
}

impl TestClient {
    fn connect(address: &str, tag: &str) -> Self {
        let dir = TempDir::new(tag);
        let bookmark = Bookmark {
            address: address.to_owned(),
            nickname: "tester".into(),
            ..Bookmark::default()
        };
        let mut options = bookmark_options(&bookmark, &PLAIN).unwrap();
        options.allow_insecure = true;
        let connection =
            Connection::start_with_policy(dir.path().to_owned(), options, &PLAIN, fast_policy())
                .unwrap();
        let chat = connection.chat_with_options(ChatOptions::recommended());
        Self {
            connection,
            chat,
            dir,
        }
    }

    fn status(&self) -> Status {
        self.connection.status_since(0).expect("status available")
    }

    async fn wait_connected(&self) -> Status {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let status = self.status();
            if status.phase == "connected" && status.snapshot.is_some() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "client did not connect: phase={} message={}",
                status.phase,
                status.message
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

async fn wait_snapshot(
    chat: &ChatHandle,
    what: &str,
    mut ready: impl FnMut(&ChatSnapshot) -> bool,
) -> ChatSnapshot {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let snapshot = chat.snapshot();
        if ready(&snapshot) {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: {snapshot:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn assert_old_server_attachment_error(error: ChatError) {
    assert!(
        matches!(error, ChatError::AttachmentsUnsupported),
        "expected AttachmentsUnsupported, got {error:?}"
    );
    assert_eq!(error.to_string(), "此服务器版本过旧，不支持附件");
}

async fn legacy_server_degrades(include_history_flag: bool) {
    let mut server = MockServer::start(
        if include_history_flag {
            "legacy-false"
        } else {
            "legacy-missing"
        },
        MockConfig::legacy(include_history_flag),
    )
    .await;
    let client = TestClient::connect(&server.address, "legacy");
    let status = client.wait_connected().await;
    assert!(
        !status.chat_history,
        "old server must report chat_history=false"
    );

    let snapshot = wait_snapshot(
        &client.chat,
        "legacy histories marked unsupported",
        |snapshot| {
            !snapshot.chat_history
                && snapshot.active_channel.as_deref() == Some("lobby")
                && snapshot.channel.status == TimelineStatus::Unsupported
                && snapshot.server.status == TimelineStatus::Unsupported
        },
    )
    .await;
    assert!(!snapshot.capabilities.history);
    assert!(
        !snapshot.capabilities.attach_files,
        "attachments must be disabled even for an administrator on an old server"
    );
    assert!(snapshot.capabilities.channel_text);
    assert!(snapshot.capabilities.server_text);
    assert!(snapshot.degraded_reason.as_deref().is_some_and(|reason| {
        reason.contains("chat_history=false") && reason.contains("附件功能已禁用")
    }));

    let history_error = client
        .chat
        .wait_loaded(ChatScope::Channel)
        .await
        .unwrap_err();
    assert!(matches!(history_error, ChatError::UnsupportedHistory));
    let server_history_error = client
        .chat
        .wait_loaded(ChatScope::Server)
        .await
        .unwrap_err();
    assert!(matches!(
        server_history_error,
        ChatError::UnsupportedHistory
    ));

    // Every attachment entry point is rejected before any HTTP request, with
    // the exact user-facing message.
    assert_old_server_attachment_error(client.chat.attachment_limits().await.unwrap_err());
    let upload_error = match client
        .chat
        .upload_attachment(AttachmentUpload::from_bytes("old.txt", b"x".to_vec()))
        .await
    {
        Ok(_) => panic!("old server must not start an upload"),
        Err(error) => error,
    };
    assert_old_server_attachment_error(upload_error);
    assert_old_server_attachment_error(
        client
            .chat
            .publish_attachment("lobby", "some-id", "caption")
            .await
            .unwrap_err(),
    );
    let target = TempDir::new("legacy-download");
    let download_error = match client
        .chat
        .download_attachment(
            "lobby",
            "some-id",
            DownloadTarget::new(target.path().join("old.bin")),
        )
        .await
    {
        Ok(_) => panic!("old server must not start a download"),
        Err(error) => error,
    };
    assert_old_server_attachment_error(download_error);
    assert_old_server_attachment_error(
        client
            .chat
            .fetch_thumbnail("lobby", "some-id")
            .await
            .unwrap_err(),
    );
    assert_old_server_attachment_error(
        client
            .chat
            .fetch_preview("lobby", "some-id")
            .await
            .unwrap_err(),
    );
    assert_old_server_attachment_error(
        client
            .chat
            .fetch_image(
                "lobby",
                &ycall_core::AttachmentInfo {
                    id: "some-id".into(),
                    name: "old.png".into(),
                    size: 1,
                    created: None,
                    kind: Some(ycall_core::AttachmentKind::Image),
                    mime: Some("image/png".into()),
                    width: Some(1),
                    height: Some(1),
                    thumbnail: None,
                },
            )
            .await
            .unwrap_err(),
    );

    // Sending still works and the live message is displayed even when the old
    // server's text event has no seq/created_at.
    let receipt = client
        .chat
        .send_channel_text("old server hello")
        .await
        .unwrap();
    assert_eq!(receipt.seq, None);
    assert_eq!(receipt.created_at, None);
    let snapshot = wait_snapshot(&client.chat, "legacy sent message", |snapshot| {
        snapshot
            .channel
            .messages
            .iter()
            .any(|message| message.text == "old server hello")
    })
    .await;
    let sent = snapshot
        .channel
        .messages
        .iter()
        .find(|message| message.text == "old server hello")
        .unwrap();
    assert_eq!(sent.seq, None);
    assert_eq!(sent.created_at, None);
    assert!(matches!(sent.key, ycall_core::MessageKey::Local(_)));

    // Server broadcast send + event also work in degraded mode.
    let receipt = client
        .chat
        .send_server_text("old server broadcast")
        .await
        .unwrap();
    assert_eq!(receipt.seq, None);
    server
        .control
        .send(json!({
            "type": "server_text",
            "uid": "other-uid",
            "nickname": "Other",
            "text": "incoming server broadcast",
        }))
        .unwrap();
    server
        .control
        .send(json!({
            "type": "text",
            "channel": "lobby",
            "uid": "other-uid",
            "nickname": "Other",
            "text": "incoming live text",
        }))
        .unwrap();
    let snapshot = wait_snapshot(&client.chat, "legacy live events", |snapshot| {
        snapshot
            .server
            .messages
            .iter()
            .any(|message| message.text == "incoming server broadcast")
            && snapshot
                .channel
                .messages
                .iter()
                .any(|message| message.text == "incoming live text")
    })
    .await;
    assert!(
        snapshot
            .server
            .messages
            .iter()
            .any(|message| message.text == "old server broadcast")
    );
    assert!(
        snapshot
            .channel
            .messages
            .iter()
            .any(|message| message.text == "old server hello")
    );
    // Legacy Status.messages keeps receiving live channel text for the old UI.
    assert!(
        client
            .status()
            .messages
            .iter()
            .any(|message| message.text == "incoming live text"),
        "legacy Status.messages should continue to receive live text"
    );

    // No history request may be emitted to a server that advertised
    // chat_history=false or omitted it.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let mut seen = Vec::new();
    while let Ok(command) = server.commands.try_recv() {
        seen.push(command);
    }
    assert!(
        !seen.iter().any(|command| command["type"] == "history"),
        "old server must not receive history requests: {seen:?}"
    );
    assert!(
        seen.iter().any(|command| command["type"] == "text"),
        "send commands should still reach the server: {seen:?}"
    );
}

#[tokio::test]
async fn mock_legacy_challenge_missing_history_flag_degrades_to_live_only() {
    legacy_server_degrades(false).await;
}

#[tokio::test]
async fn mock_legacy_challenge_false_history_flag_degrades_to_live_only() {
    legacy_server_degrades(true).await;
}

fn directory_files(path: &Path) -> Vec<(String, Vec<u8>)> {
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

#[tokio::test]
async fn mock_history_permission_denial_and_attachment_permission_are_classified() {
    let mut server = MockServer::start("denied", MockConfig::denied_history()).await;
    let client = TestClient::connect(&server.address, "denied");
    let status = client.wait_connected().await;
    assert!(status.chat_history);

    let error = client
        .chat
        .wait_loaded(ChatScope::Channel)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ChatError::Permission(message) if message.contains("没有读取此频道消息的权限")),
        "expected Permission, got {error:?}"
    );
    assert!(error.to_string().contains("没有读取此频道消息的权限"));

    let snapshot = wait_snapshot(&client.chat, "permission error recorded", |snapshot| {
        snapshot.channel.last_error.is_some()
    })
    .await;
    assert!(matches!(
        snapshot.channel.last_error,
        Some(ChatError::Permission(_))
    ));
    assert!(!snapshot.capabilities.attach_files);
    assert!(!snapshot.capabilities.server_text);
    assert!(snapshot.capabilities.read_messages);
    assert!(snapshot.chat_history);

    // Attachment operations require both attach_files and channel text. The
    // snapshot does not grant attach_files, so the client rejects locally.
    let limits_error = client.chat.attachment_limits().await.unwrap_err();
    assert!(
        matches!(&limits_error, ChatError::Permission(message) if message.contains("发送附件")),
        "expected Permission, got {limits_error:?}"
    );
    let upload_error = match client
        .chat
        .upload_attachment(AttachmentUpload::from_bytes("denied.txt", b"x".to_vec()))
        .await
    {
        Ok(_) => panic!("upload without attach_files must be rejected"),
        Err(error) => error,
    };
    assert!(matches!(upload_error, ChatError::Permission(_)));
    let publish_error = client
        .chat
        .publish_attachment("lobby", "id", "")
        .await
        .unwrap_err();
    assert!(matches!(publish_error, ChatError::Permission(_)));

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut history_commands = Vec::new();
    while Instant::now() < deadline {
        while let Ok(command) = server.commands.try_recv() {
            if command["type"] == "history" {
                history_commands.push(command);
            }
        }
        if !history_commands.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        history_commands
            .iter()
            .any(|command| command["scope"] == "channel"),
        "history request should have been sent: {history_commands:?}"
    );

    // The session token arrived in Welcome but must stay in memory: no file
    // under the client directory may contain it.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let token = MOCK_SESSION_TOKEN.as_bytes();
    for (name, bytes) in directory_files(client.dir.path()) {
        let leaked = bytes.windows(token.len()).any(|window| window == token);
        assert!(!leaked, "session token was persisted in {name}");
    }
}
