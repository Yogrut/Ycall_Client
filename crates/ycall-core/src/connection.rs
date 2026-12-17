//! Owns one Server control session, separate from the not-yet-implemented native
//! media transport. One async I/O thread owns the socket; UI only queues bounded
//! commands and reads a versioned projection. No Server/ID business code is linked.
use crate::command::Command;
use crate::identity::Identity;
use crate::models::{Snapshot, TextMessage, VoiceEndpoint};
use crate::protection::KeyProtection;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{Instant, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroize;

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
pub struct Options {
    pub(crate) address: String,
    pub(crate) nickname: String,
    pub(crate) password: String,
    pub(crate) channel_password: String,
    pub(crate) default_channel: String,
}
impl Drop for Options {
    fn drop(&mut self) {
        self.password.zeroize();
        self.channel_password.zeroize();
    }
}
#[derive(Clone)]
pub struct Status {
    pub revision: u64,
    pub phase: String,
    pub message: String,
    pub uid: String,
    pub password_required: bool,
    pub channel_password_required: bool,
    pub snapshot: Option<Snapshot>,
    pub messages: Arc<std::collections::VecDeque<TextMessage>>,
    pub chat_reply: Option<(u64, bool)>,
    pub server_id: String,
    pub voice_endpoint: Option<VoiceEndpoint>,
}
impl Status {
    pub fn channel_id(&self) -> &str {
        self.snapshot
            .as_ref()
            .and_then(|snapshot| {
                snapshot
                    .members
                    .iter()
                    .find(|member| member.uid == self.uid)
            })
            .map_or("", |member| member.channel.as_str())
    }
}
impl Default for Status {
    fn default() -> Self {
        Self {
            revision: 1,
            phase: "connecting".into(),
            message: "正在连接".into(),
            uid: String::new(),
            password_required: false,
            channel_password_required: false,
            snapshot: None,
            messages: Arc::default(),
            chat_reply: None,
            server_id: String::new(),
            voice_endpoint: None,
        }
    }
}
pub struct Connection {
    state: Arc<Mutex<Status>>,
    cancel: CancellationToken,
    commands: mpsc::Sender<Value>,
}
fn edit(state: &Mutex<Status>, action: impl FnOnce(&mut Status)) {
    let mut status = state.lock().unwrap_or_else(|e| e.into_inner());
    action(&mut status);
    status.revision += 1;
}
pub fn origin(address: &str) -> Result<String, String> {
    let url = url::Url::parse(address).map_err(|_| "请输入完整 HTTP/HTTPS 服务器地址")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err("请输入不含路径和账户的 HTTP/HTTPS 服务器地址".into());
    }
    Ok(url.origin().ascii_serialization())
}
fn validate_snapshot(value: &Value, uid: &str) -> Result<(), String> {
    let channels = value["channels"].as_array().ok_or("服务器频道数据无效")?;
    let members = value["members"].as_array().ok_or("服务器成员数据无效")?;
    if !value["access"]["admin"].is_boolean()
        || !value["access"]["server"].is_array()
        || !value["access"]["channels"].is_array()
    {
        return Err("服务器权限组或频道数据无效".into());
    }
    let mut ids = HashSet::new();
    for c in channels {
        let id = c["id"].as_str().ok_or("频道标识无效")?;
        if id.is_empty()
            || id.len() > 128
            || !ids.insert(id)
            || c["name"]
                .as_str()
                .is_none_or(|s| s.is_empty() || s.len() > 512)
            || !matches!(c["kind"].as_str(), Some("voice" | "text"))
        {
            return Err("频道数据无效".into());
        }
    }
    if !members
        .iter()
        .any(|m| m["uid"] == uid && m["channel"].as_str().is_some_and(|c| ids.contains(c)))
    {
        return Err("服务器未确认当前成员频道".into());
    }
    let mut member_ids = HashSet::new();
    for m in members {
        if m["uid"]
            .as_str()
            .is_none_or(|s| s.len() != 43 || !member_ids.insert(s))
            || m["nickname"].as_str().is_none_or(|s| s.len() > 256)
            || m["channel"].as_str().is_none_or(|s| !ids.contains(s))
        {
            return Err("成员数据无效".into());
        }
    }
    Ok(())
}
fn parse_snapshot(value: &Value, uid: &str) -> Result<Snapshot, String> {
    validate_snapshot(value, uid)?;
    serde_json::from_value(value.clone()).map_err(|_| "服务器频道数据无效".into())
}
async fn send(socket: &mut Socket, command: Value) -> Result<(), String> {
    timeout(
        Duration::from_secs(5),
        socket.send(Message::Text(command.to_string().into())),
    )
    .await
    .map_err(|_| "发送超时")?
    .map_err(|e| e.to_string())
}
async fn receive(socket: &mut Socket) -> Result<Value, String> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                return serde_json::from_str(&text).map_err(|_| "服务器响应格式无效".into());
            }
            Some(Ok(Message::Ping(_))) => {
                socket.flush().await.map_err(|e| e.to_string())?;
            }
            Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Close(_))) | None => return Err("服务器连接已结束".into()),
            Some(Ok(_)) => return Err("控制连接只支持 JSON 文本".into()),
            Some(Err(e)) => return Err(e.to_string()),
        }
    }
}
async fn run(
    directory: PathBuf,
    mut options: Options,
    state: Arc<Mutex<Status>>,
    mut commands: mpsc::Receiver<Value>,
    protection: &'static dyn KeyProtection,
) -> Result<(), String> {
    let address = origin(&options.address)?;
    let identity = Identity::load(&directory, protection)?;
    edit(&state, |s| s.uid = identity.uid.clone());
    let endpoint = format!("{}/api/ycall/ws", address.replacen("http", "ws", 1));
    let config = WebSocketConfig::default()
        .max_message_size(Some(150000))
        .max_frame_size(Some(150000));
    let (mut socket, _) = timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async_with_config(endpoint, Some(config), true),
    )
    .await
    .map_err(|_| "连接超时")?
    .map_err(|e| format!("无法连接，请检查地址、HTTP/HTTPS 协议及证书：{e}"))?;
    let handshake = async {
        let challenge = receive(&mut socket).await?;
        let server = challenge["server"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 64)
            .ok_or("服务器身份无效")?
            .to_owned();
        let nonce = challenge["nonce"].as_str().ok_or("服务器挑战无效")?;
        if challenge["type"] != "challenge"
            || challenge["version"] != 1
            || STANDARD.decode(nonce).map_or(true, |b| b.len() != 32)
        {
            return Err("服务器协议不兼容".into());
        }
        crate::pins::pin(&directory, &address, &server, false)?;
        let password_required = challenge["password_required"]
            .as_bool()
            .ok_or("服务器密码状态无效")?;
        let channel_password_required = challenge["channel_password_required"]
            .as_bool()
            .ok_or("频道密码状态无效")?;
        edit(&state, |s| {
            s.password_required = password_required;
            s.channel_password_required = channel_password_required;
        });
        if (password_required && options.password.is_empty())
            || (channel_password_required && options.channel_password.is_empty())
        {
            return Err("请输入连接密码".into());
        }
        send(&mut socket, json!({"type":"auth","version":1,"audience":address,"public_key":identity.public,"signature":identity.sign(&server, nonce, &address),"nickname":options.nickname,"password":options.password,"channel_password":options.channel_password})).await?;
        let welcome = receive(&mut socket).await?;
        if welcome["type"] == "end" {
            return Err(welcome["message"].as_str().unwrap_or("身份验证失败").into());
        }
        if welcome["type"] != "welcome"
            || welcome["uid"] != identity.uid
            || welcome["server"] != server
        {
            return Err("服务器身份验证响应无效".into());
        }
        let snapshot = parse_snapshot(&welcome["snapshot"], &identity.uid)?;
        crate::pins::pin(&directory, &address, &server, true)?;
        edit(&state, |s| {
            s.phase = "connected".into();
            s.message = "已连接服务器".into();
            s.snapshot = Some(snapshot.clone());
            s.uid = identity.uid.clone();
            s.server_id = server.clone();
        });
        Ok::<Snapshot, String>(snapshot)
    };
    let snapshot = timeout(Duration::from_secs(12), handshake)
        .await
        .map_err(|_| "身份验证超时")??;
    options.password.zeroize();
    let mut counter = 0u64;
    let mut pending = HashSet::new();
    // Control admission is not audio readiness. Until native media is implemented,
    // explicitly publish disabled capture/playback instead of claiming an open mic.
    counter += 1;
    pending.insert(counter.to_string());
    send(
        &mut socket,
        json!({"type":"controls","request":counter.to_string(),"send":false,"receive":false}),
    )
    .await?;
    if !options.default_channel.is_empty()
        && let Some(channel) = snapshot
            .channels
            .iter()
            .find(|channel| channel.name == options.default_channel)
    {
        counter += 1;
        pending.insert(counter.to_string());
        send(&mut socket, json!({"type":"join","request":counter.to_string(),"channel":channel.id,"password":options.channel_password})).await?;
    }
    options.channel_password.zeroize();
    let mut ping = tokio::time::interval_at(
        Instant::now() + Duration::from_secs(15),
        Duration::from_secs(15),
    );
    let mut awaiting_ping = None;
    let mut awaiting_chat = None;
    loop {
        let command = tokio::select! {
            _ = ping.tick() => {
                if awaiting_ping.is_some() { return Err("服务器保活响应超时".into()); }
                Some(json!({"type":"ping"}))
            },
            command = commands.recv() => command,
            event = receive(&mut socket) => {
                let event = event?;
                match event["type"].as_str() {
                    Some("snapshot") => {
                        let next = parse_snapshot(&event["snapshot"], &identity.uid)?;
                        edit(&state, |s| {
                            let previous_channel = s.channel_id().to_owned();
                            s.snapshot = Some(next);
                            if previous_channel != s.channel_id() {
                                s.messages = Arc::default();
                            }
                        });
                    }
                    Some("text") => {
                        if let Ok(message) = serde_json::from_value::<TextMessage>(event.clone()) {
                            edit(&state, |s| {
                                if message.channel == s.channel_id() && !s.channel_id().is_empty() {
                                    const MESSAGE_LIMIT: usize = 200;
                                    let messages = Arc::make_mut(&mut s.messages);
                                    if messages.len() == MESSAGE_LIMIT {
                                        messages.pop_front();
                                    }
                                    messages.push_back(message);
                                }
                            });
                        }
                    }
                    Some("end") => return Err(event["message"].as_str().unwrap_or("服务器已断开").into()),
                    Some("result") => {
                        let id = event["request"].as_str().ok_or("请求响应无效")?;
                        if !pending.remove(id) { return Err("服务器响应请求标识无效".into()); }
                        if awaiting_ping.as_deref() == Some(id) {
                            awaiting_ping = None;
                            continue;
                        }
                        let ok = event["ok"] == true;
                        edit(&state, |s| {
                            if let Some(chat_id) = awaiting_chat.filter(|n: &u64| n.to_string() == id) {
                                awaiting_chat = None;
                                s.chat_reply = Some((chat_id, ok));
                            }
                            if !ok {
                                s.message = event["message"].as_str().unwrap_or("操作被拒绝").into();
                            }
                        });
                    }
                    Some("notice") => edit(&state, |s| s.message = event["message"].as_str().unwrap_or("服务器通知").into()),
                    Some("voice_endpoint") => {
                        if let Ok(endpoint) =
                            serde_json::from_value::<VoiceEndpoint>(event.clone())
                        {
                            edit(&state, |s| s.voice_endpoint = Some(endpoint));
                        }
                    }
                    Some("challenge" | "welcome") | None => return Err("服务器连接状态无效".into()),
                    Some(_) => {}, // Media/management events are not implemented by this control-only stage.
                }
                continue;
            }
        };
        let Some(mut command) = command else {
            return Ok(());
        };
        if command["type"] == "voice" {
            edit(&state, |s| s.voice_endpoint = None);
        }
        if pending.len() >= 16 {
            return Err("服务器请求未完成，已停止连接".into());
        }
        counter += 1;
        let request = counter.to_string();
        if command["type"] == "ping" {
            awaiting_ping = Some(request.clone());
        }
        if command["type"] == "text" {
            // The draft is scoped locally. The server derives the target from this session.
            let channel = command
                .as_object_mut()
                .and_then(|fields| fields.remove("channel"));
            let current = state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .channel_id()
                .to_owned();
            if channel.as_ref().and_then(Value::as_str) != Some(current.as_str())
                || current.is_empty()
            {
                edit(&state, |s| {
                    s.chat_reply = Some((counter, false));
                    s.message = "频道已切换，消息未发送".into();
                });
                continue;
            }
            awaiting_chat = Some(counter);
        }
        command["request"] = request.clone().into();
        pending.insert(request);
        send(&mut socket, command).await?;
    }
}

impl Connection {
    pub fn start(directory: PathBuf, options: Options) -> Result<Self, String> {
        Self::start_with(directory, options, crate::protection::platform())
    }

    pub fn start_with(
        directory: PathBuf,
        options: Options,
        protection: &'static dyn KeyProtection,
    ) -> Result<Self, String> {
        origin(&options.address)?;
        if options.nickname.trim().is_empty() || options.nickname.chars().count() > 64 {
            return Err("请输入有效昵称".into());
        }
        let state = Arc::new(Mutex::new(Status::default()));
        let cancel = CancellationToken::new();
        let (commands, receiver) = mpsc::channel(8);
        let worker_state = state.clone();
        let stop = cancel.clone();
        thread::Builder::new()
            .name("ycall-control".into())
            .spawn(move || {
                let result = run_worker(
                    directory,
                    options,
                    &worker_state,
                    stop,
                    receiver,
                    protection,
                );
                edit(&worker_state, |status| {
                    status.phase = "disconnected".into();
                    status.snapshot = None;
                    status.voice_endpoint = None;
                    status.message = result.err().unwrap_or_else(|| "已断开服务器".into());
                });
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            state,
            cancel,
            commands,
        })
    }

    pub fn status_since(&self, revision: u64) -> Option<Status> {
        let status = self.state.lock().unwrap_or_else(|error| error.into_inner());
        (status.revision != revision).then(|| status.clone())
    }

    pub fn send(&self, command: Command) -> Result<(), String> {
        self.commands
            .try_send(command.to_json())
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => "请求队列已满".into(),
                mpsc::error::TrySendError::Closed(_) => "服务器已断开".into(),
            })
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn run_worker(
    directory: PathBuf,
    options: Options,
    state: &Arc<Mutex<Status>>,
    stop: CancellationToken,
    receiver: mpsc::Receiver<Value>,
    protection: &'static dyn KeyProtection,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(2)
        .build()
        .map_err(|error| error.to_string())?;
    let result = runtime.block_on(async {
        tokio::select! {
            biased;
            _ = stop.cancelled() => Ok(()),
            result = run(directory, options, state.clone(), receiver, protection) => result,
        }
    });
    // An OS DNS lookup can outlive cancellation. Bound shutdown on the worker.
    runtime.shutdown_timeout(Duration::from_millis(100));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ChannelKind;
    use serde_json::json;

    fn uid() -> String {
        "a".repeat(43)
    }

    fn valid_snapshot() -> Value {
        json!({
            "access": {"admin": true, "server": ["Speak"], "channels": []},
            "server": {"name": "Test", "welcome": "hi", "max_members": 20},
            "channels": [
                {"id": "voice", "name": "Voice", "kind": "voice", "description": "extra"},
                {"id": "text", "name": "Text", "kind": "text"}
            ],
            "members": [
                {
                    "uid": uid(),
                    "nickname": "me",
                    "channel": "text",
                    "slot": 4,
                    "admin": true,
                    "priority": true,
                    "input_muted": true,
                    "output_muted": false,
                    "permissions": {"speak": true, "text": true},
                    "unknown_field": 1
                }
            ]
        })
    }

    #[test]
    fn snapshot_parses_typed_fields_and_ignores_extra_fields() {
        let snapshot = parse_snapshot(&valid_snapshot(), &uid()).unwrap();
        assert_eq!(snapshot.channels[1].kind, ChannelKind::Text);
        assert_eq!(snapshot.server.as_ref().unwrap().name, "Test");
        let member = &snapshot.members[0];
        assert_eq!(member.slot, 4);
        assert!(member.admin);
        assert!(member.priority);
        assert!(member.input_muted);
        assert!(!member.output_muted);
        assert!(member.permissions.speak);
        assert!(member.permissions.text);
        assert!(!member.permissions.upload);
    }

    #[test]
    fn validate_snapshot_keeps_the_original_rules_and_messages() {
        let uid = uid();
        assert!(validate_snapshot(&valid_snapshot(), &uid).is_ok());

        let mut value = valid_snapshot();
        value["channels"] = json!(1);
        assert_eq!(
            validate_snapshot(&value, &uid).unwrap_err(),
            "服务器频道数据无效"
        );

        let mut value = valid_snapshot();
        value["members"] = json!({});
        assert_eq!(
            validate_snapshot(&value, &uid).unwrap_err(),
            "服务器成员数据无效"
        );

        let mut value = valid_snapshot();
        value["access"]["admin"] = json!("yes");
        assert_eq!(
            validate_snapshot(&value, &uid).unwrap_err(),
            "服务器权限组或频道数据无效"
        );

        let mut value = valid_snapshot();
        value["channels"][1]["kind"] = json!("video");
        assert_eq!(validate_snapshot(&value, &uid).unwrap_err(), "频道数据无效");

        let mut value = valid_snapshot();
        value["channels"][1]["id"] = json!("voice");
        assert_eq!(validate_snapshot(&value, &uid).unwrap_err(), "频道数据无效");

        let mut value = valid_snapshot();
        value["channels"][1]["name"] = json!("");
        assert_eq!(validate_snapshot(&value, &uid).unwrap_err(), "频道数据无效");

        let mut value = valid_snapshot();
        value["channels"][1]["id"] = json!("x".repeat(129));
        assert_eq!(validate_snapshot(&value, &uid).unwrap_err(), "频道数据无效");

        let mut value = valid_snapshot();
        let mut other = value["members"][0].clone();
        other["uid"] = json!("short");
        value["members"].as_array_mut().unwrap().push(other);
        assert_eq!(validate_snapshot(&value, &uid).unwrap_err(), "成员数据无效");

        let mut value = valid_snapshot();
        let mut other = value["members"][0].clone();
        other["channel"] = json!("missing");
        value["members"].as_array_mut().unwrap().push(other);
        assert_eq!(validate_snapshot(&value, &uid).unwrap_err(), "成员数据无效");

        let mut value = valid_snapshot();
        let duplicate = value["members"][0].clone();
        value["members"].as_array_mut().unwrap().push(duplicate);
        assert_eq!(validate_snapshot(&value, &uid).unwrap_err(), "成员数据无效");

        let mut value = valid_snapshot();
        value["members"][0]["nickname"] = json!("x".repeat(257));
        assert_eq!(validate_snapshot(&value, &uid).unwrap_err(), "成员数据无效");

        let mut value = valid_snapshot();
        value["members"][0]["uid"] = json!("b".repeat(43));
        assert_eq!(
            validate_snapshot(&value, &uid).unwrap_err(),
            "服务器未确认当前成员频道"
        );
    }

    #[test]
    fn command_json_matches_previous_ui_shapes() {
        assert_eq!(
            Command::Join {
                channel: "channel".into(),
                password: String::new()
            }
            .to_json(),
            json!({"type": "join", "channel": "channel", "password": ""})
        );
        assert_eq!(
            Command::Text {
                channel: "channel".into(),
                text: "hello".into()
            }
            .to_json(),
            json!({"type": "text", "scope": "channel", "channel": "channel", "text": "hello"})
        );
    }

    #[test]
    fn text_message_requires_text_while_permissions_default_to_speak() {
        assert!(
            serde_json::from_value::<TextMessage>(
                json!({"uid": "u", "nickname": "n", "channel": "text"})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<TextMessage>(
                json!({"uid": "u", "nickname": "n", "channel": "text", "text": "hi"})
            )
            .is_ok()
        );
        assert!(crate::models::Permissions::default().speak);
        let member: crate::models::Member =
            serde_json::from_value(json!({"uid": "u", "nickname": "n", "channel": "text"}))
                .unwrap();
        assert!(member.permissions.speak);
        let member: crate::models::Member = serde_json::from_value(
            json!({"uid": "u", "nickname": "n", "channel": "text", "permissions": {"text": true}}),
        )
        .unwrap();
        assert!(member.permissions.speak);
        assert!(member.permissions.text);
    }

    #[test]
    fn voice_and_controls_commands_match_the_server_json() {
        assert_eq!(
            Command::Voice {
                request: "v1".into()
            }
            .to_json(),
            json!({"type": "voice", "request": "v1"})
        );
        assert_eq!(
            Command::Controls {
                request: "c1".into(),
                send: true,
                receive: false
            }
            .to_json(),
            json!({"type": "controls", "request": "c1", "send": true, "receive": false})
        );
    }

    #[test]
    fn voice_endpoint_event_parses_all_fields_for_both_protocol_values() {
        for protocol in [1u8, 2u8] {
            let endpoint: VoiceEndpoint = serde_json::from_value(json!({
                "type": "voice_endpoint",
                "request": "7",
                "voice": "d93821eb-6aa4-4219-acdc-c51ddea79a85",
                "protocol": protocol,
                "address": "127.0.0.1:30500",
                "server_key": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                "max_datagram": 1200,
                "max_opus": 960
            }))
            .unwrap();
            assert_eq!(endpoint.request, "7");
            assert_eq!(endpoint.protocol, protocol);
            assert_eq!(endpoint.address, "127.0.0.1:30500");
            assert_eq!(endpoint.max_datagram, 1200);
            assert_eq!(endpoint.max_opus, 960);
        }
    }
}
