//! Owns one Server control session, separate from the not-yet-implemented native
//! media transport. One async I/O thread owns the socket; UI only queues bounded
//! commands and reads a versioned projection. No Server/ID business code is linked.
use crate::chat::{ChatHandle, ChatNotice, ChatOptions, ChatRuntime, ChatWsCommand};
use crate::command::Command;
use crate::identity::Identity;
use crate::models::{Snapshot, TextMessage, VoiceEndpoint};
use crate::protection::KeyProtection;
use crate::reconnect::{ReconnectPolicy, ReconnectStatus};
use crate::tls::{
    self, IdentityChangeKind, TlsFailure, TlsObservation, TrustConfirm, TrustNotice, TrustPrompt,
    TrustPromptKind,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use tokio::{
    sync::{broadcast, mpsc},
    time::{Instant, timeout},
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroize;

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Repository public default for the TLS control/files TCP port. It is applied
/// only when an address omits a port; explicit ports (including 443) are kept.
/// This default is published and must be replaced by deployments.
pub const DEFAULT_CONTROL_PORT: u16 = 21847;

pub struct Options {
    pub(crate) address: String,
    pub(crate) nickname: String,
    pub(crate) password: String,
    pub(crate) channel_password: String,
    pub(crate) default_channel: String,
    /// Explicitly permit legacy plaintext HTTP/WS for loopback servers.
    pub allow_insecure: bool,
    /// Non-interactive first-use confirmation value (`--trust-fingerprint`).
    /// It never overrides an existing pin and never bypasses a pin mismatch.
    pub trust_fingerprint: Option<String>,
    /// Explicit local reset of one server UUID's pins (`--reset-pin`) before
    /// connecting. Only this local command can trigger a new TOFU for a UUID.
    pub reset_pin: Option<String>,
    /// Interactive first-use confirmation callback (`--trust-fingerprint` is
    /// the non-interactive alternative). Used for strict first use (for
    /// example `--confirm-new-servers`) and for every fingerprint/UUID change.
    /// Default first use is silent and does not call it. Missing callback fails
    /// closed for strict/change cases.
    pub trust_confirm: Option<TrustConfirm>,
    /// Independent wait budget for `trust_confirm` (default 120 s). Expiry is
    /// treated as a decline; it is never charged to connect/handshake budgets.
    pub trust_confirm_timeout: Duration,
    /// Strict TOFU: require explicit confirmation for a first-use/new-origin
    /// identity instead of silently remembering it.
    pub confirm_new_servers: bool,
    /// Optional notice fired once after silently recording a new identity.
    pub trust_notice: Option<TrustNotice>,
}
impl Options {
    pub fn with_allow_insecure(mut self, allow: bool) -> Self {
        self.allow_insecure = allow;
        self
    }

    pub fn with_trust_fingerprint(mut self, fingerprint: impl Into<String>) -> Self {
        self.trust_fingerprint = Some(fingerprint.into());
        self
    }

    pub fn with_reset_pin(mut self, server_id: impl Into<String>) -> Self {
        self.reset_pin = Some(server_id.into());
        self
    }

    pub fn with_trust_confirm(mut self, confirm: TrustConfirm) -> Self {
        self.trust_confirm = Some(confirm);
        self
    }

    pub fn with_trust_confirm_timeout(mut self, timeout: Duration) -> Self {
        self.trust_confirm_timeout = timeout;
        self
    }

    pub fn with_confirm_new_servers(mut self, confirm: bool) -> Self {
        self.confirm_new_servers = confirm;
        self
    }

    pub fn with_trust_notice(mut self, notice: TrustNotice) -> Self {
        self.trust_notice = Some(notice);
        self
    }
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
    /// Server advertises durable history and live `seq`/`created_at` fields.
    /// False on pre-v17 servers (chat degrades to live-only messages).
    pub chat_history: bool,
    /// 0 before the first Welcome; increments on every successful control
    /// authentication, including reconnects.
    pub generation: u64,
    /// Progress while `phase == "reconnecting"`; None while connected.
    pub reconnect: Option<ReconnectStatus>,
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
            chat_history: false,
            generation: 0,
            reconnect: None,
        }
    }
}

/// Full old/new identity at a pin/UUID mismatch. Fingerprints are never
/// truncated and the payload never contains an address or port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerIdentityChange {
    pub kind: IdentityChangeKind,
    pub old_server_id: String,
    pub old_fingerprints: Vec<String>,
    pub new_server_id: String,
    pub new_fingerprint: String,
}

/// Events for UI consumers. Auto-reconnect identity changes are background
/// failures that cannot prompt, so they are emitted as events instead.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectionEvent {
    /// Automatic reconnect saw a fingerprint/UUID change, terminated without
    /// accepting it, and left every pin record untouched.
    ServerIdentityChanged(ServerIdentityChange),
}

pub struct Connection {
    state: Arc<Mutex<Status>>,
    cancel: CancellationToken,
    commands: mpsc::Sender<Value>,
    events: broadcast::Sender<ConnectionEvent>,
    chat: Arc<ChatRuntime>,
}
fn edit(state: &Mutex<Status>, action: impl FnOnce(&mut Status)) {
    let mut status = state.lock().unwrap_or_else(|e| e.into_inner());
    action(&mut status);
    status.revision += 1;
}
pub fn origin(address: &str) -> Result<String, String> {
    let raw = address.trim();
    if raw.is_empty() {
        return Err("请输入服务器地址（host、host:port 或 https://host:port）".into());
    }
    // Missing scheme defaults to https; old http:// addresses remain http and
    // are never auto-upgraded. ws/wss are accepted as aliases for http/https.
    let candidate = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("https://{raw}")
    };
    let mut url = url::Url::parse(&candidate)
        .map_err(|_| "请输入完整服务器地址（host、host:port 或 https://host:port）")?;
    let normalized_scheme = match url.scheme() {
        "http" | "ws" => "http",
        "https" | "wss" => "https",
        _ => {
            return Err(
                "只支持 https/wss（或 host、host:port）；http/ws 需显式使用 --allow-insecure 且仅限回环"
                    .into(),
            );
        }
    };
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(
            "请输入不含路径和账户的服务器地址（host、host:port 或 https://host:port）".into(),
        );
    }
    url.set_scheme(normalized_scheme)
        .map_err(|_| "服务器地址协议无效".to_string())?;
    if !has_explicit_port(raw) {
        url.set_port(Some(DEFAULT_CONTROL_PORT))
            .map_err(|_| "服务器地址协议无效".to_string())?;
    }
    Ok(url.origin().ascii_serialization())
}

/// Whether the raw address already contains an explicit port. `Url::port()`
/// cannot distinguish "omitted" from an explicit scheme-default port (such as
/// `:443`), so this must be decided from the original authority.
fn has_explicit_port(raw: &str) -> bool {
    let authority = raw
        .split_once("://")
        .map_or(raw, |(_, authority)| authority);
    let authority = authority.split(['/', '?', '#']).next().unwrap_or(authority);
    if let Some(rest) = authority.strip_prefix('[') {
        return rest
            .split_once(']')
            .is_some_and(|(_, after)| after.starts_with(':'));
    }
    authority
        .rsplit_once(':')
        .is_some_and(|(_, port)| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()))
}

fn control_endpoint(origin: &str) -> Result<String, String> {
    if let Some(rest) = origin.strip_prefix("https://") {
        Ok(format!("wss://{rest}/api/ycall/ws"))
    } else if let Some(rest) = origin.strip_prefix("http://") {
        Ok(format!("ws://{rest}/api/ycall/ws"))
    } else {
        Err("服务器地址协议无效".into())
    }
}

pub fn is_loopback_origin(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Validate scheme/trust-option policy after normalizing the address.
fn validate_transport(address: &str, options: &Options) -> Result<(), String> {
    let insecure = address.starts_with("http://");
    if insecure {
        if !options.allow_insecure {
            return Err(if is_loopback_origin(address) {
                "警告：未加密的 HTTP/WS 连接已被拒绝；请改用 https/wss，仅在回环测试时显式加 --allow-insecure"
                    .into()
            } else {
                "警告：非回环地址的明文 HTTP/WS 连接被拒绝；请改用 https/wss（--allow-insecure 仅允许回环）"
                    .into()
            });
        }
        if !is_loopback_origin(address) {
            return Err(
                "警告：非回环地址的明文 HTTP/WS 连接被拒绝；请改用 https/wss（--allow-insecure 仅允许回环）"
                    .into(),
            );
        }
        if options.trust_fingerprint.is_some() {
            return Err("--trust-fingerprint 仅用于 TLS 连接；明文模式没有证书指纹".into());
        }
    }
    if let Some(fingerprint) = &options.trust_fingerprint
        && !tls::is_valid_fingerprint(fingerprint)
    {
        return Err("--trust-fingerprint 必须是 43 位 base64url SPKI SHA-256 指纹".into());
    }
    if let Some(server_id) = &options.reset_pin {
        tls::validate_server_id(server_id)?;
    }
    Ok(())
}

fn validated_origin(options: &Options) -> Result<String, String> {
    let address = origin(&options.address)?;
    validate_transport(&address, options)?;
    Ok(address)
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
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);

fn describe_wait(wait: Duration) -> String {
    if wait.as_secs() > 0 && wait.subsec_nanos() == 0 {
        format!("{} 秒", wait.as_secs())
    } else if wait.as_secs() == 0 {
        format!("{} 毫秒", wait.as_millis())
    } else {
        format!("{:.2} 秒", wait.as_secs_f64())
    }
}

/// Ask for first-use confirmation with its own deadline. The callback may block
/// (console stdin), so it runs on a dedicated thread while the async worker
/// keeps observing cancellation and the independent timeout. Expiry is a
/// decline; the late callback result is ignored and can never trigger Auth.
async fn confirm_trust(
    confirm: &TrustConfirm,
    prompt: TrustPrompt,
    wait: Duration,
) -> Result<bool, RunError> {
    let confirm = confirm.clone();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("ycall-trust-confirm".into())
        .spawn(move || {
            let _ = sender.send(confirm(&prompt));
        })
        .map_err(|error| RunError::terminal(format!("无法启动服务器证书指纹确认：{error}")))?;
    match timeout(wait, receiver).await {
        Ok(Ok(Ok(true))) => Ok(true),
        Ok(Ok(Ok(false))) => Ok(false),
        Ok(Ok(Err(error))) => Err(RunError::terminal(format!(
            "确认服务器证书指纹失败：{error}"
        ))),
        Ok(Err(_)) => Err(RunError::terminal(
            "确认服务器证书指纹失败：确认输入意外结束",
        )),
        Err(_) => Err(RunError::terminal(format!(
            "等待确认服务器证书指纹超时（{}）；已取消连接，未登录、未发送登录信息、未保存 pin、未修改记录；请重新运行以重新发起",
            describe_wait(wait)
        ))),
    }
}

/// Close the short-lived identity probe before a human is asked. The probe has
/// never sent Auth and must not stay open through the confirmation window: the
/// server may close an unauthenticated connection after its bounded pre-Auth
/// wait. The callback itself runs on a separate thread.
async fn confirm_after_closing_probe(
    mut socket: Socket,
    confirm: &TrustConfirm,
    prompt: TrustPrompt,
    state: &Arc<Mutex<Status>>,
    wait: Duration,
    status_message: String,
) -> Result<bool, RunError> {
    let _ = timeout(Duration::from_millis(500), socket.close(None)).await;
    drop(socket);
    edit(state, |status| status.message = status_message);
    confirm_trust(confirm, prompt, wait).await
}

fn event_from_failure(failure: &TlsFailure) -> Option<ConnectionEvent> {
    match failure {
        TlsFailure::FingerprintChanged {
            server_id,
            old,
            new,
        } => Some(ConnectionEvent::ServerIdentityChanged(
            ServerIdentityChange {
                kind: IdentityChangeKind::FingerprintChanged,
                old_server_id: server_id.clone(),
                old_fingerprints: old.clone(),
                new_server_id: server_id.clone(),
                new_fingerprint: new.clone(),
            },
        )),
        TlsFailure::ServerIdChanged {
            old_server_id,
            old,
            new_server_id,
            new,
        } => Some(ConnectionEvent::ServerIdentityChanged(
            ServerIdentityChange {
                kind: IdentityChangeKind::ServerIdChanged,
                old_server_id: old_server_id.clone(),
                old_fingerprints: old.clone(),
                new_server_id: new_server_id.clone(),
                new_fingerprint: new.clone(),
            },
        )),
        TlsFailure::Invalid(_) => None,
    }
}

fn is_identity_change(failure: &TlsFailure) -> bool {
    matches!(
        failure,
        TlsFailure::FingerprintChanged { .. } | TlsFailure::ServerIdChanged { .. }
    )
}

fn emit_identity_change(events: &broadcast::Sender<ConnectionEvent>, failure: &TlsFailure) -> bool {
    let event = event_from_failure(failure);
    let changed = event.is_some();
    if let Some(event) = event {
        let _ = events.send(event);
    }
    changed
}

fn prompt_for_change(failure: &TlsFailure) -> Option<TrustPrompt> {
    match failure {
        TlsFailure::FingerprintChanged {
            server_id,
            old,
            new,
        } => Some(TrustPrompt {
            kind: TrustPromptKind::IdentityChange(IdentityChangeKind::FingerprintChanged),
            server_id: server_id.clone(),
            fingerprint: new.clone(),
            previous_fingerprints: old.clone(),
            old_server_id: None,
        }),
        TlsFailure::ServerIdChanged {
            old_server_id,
            old,
            new_server_id,
            new,
        } => Some(TrustPrompt {
            kind: TrustPromptKind::IdentityChange(IdentityChangeKind::ServerIdChanged),
            server_id: new_server_id.clone(),
            fingerprint: new.clone(),
            previous_fingerprints: old.clone(),
            old_server_id: Some(old_server_id.clone()),
        }),
        TlsFailure::Invalid(_) => None,
    }
}

/// Compare the presented certificate against records loaded before this
/// attempt. This mirrors `PinVerifier` for the un-pinned change probe: the
/// verifier cannot enforce pins there because it must be able to read the new
/// certificate, so the connection layer classifies the result before any Auth.
fn classify_identity_change(
    expected_origin_uuid: Option<&str>,
    cert_pins: &BTreeMap<String, Vec<String>>,
    server: &str,
    cert: &tls::CertInfo,
) -> Option<TlsFailure> {
    if let Some(expected) = expected_origin_uuid
        && expected != server
    {
        return Some(TlsFailure::ServerIdChanged {
            old_server_id: expected.to_owned(),
            old: cert_pins.get(expected).cloned().unwrap_or_default(),
            new_server_id: server.to_owned(),
            new: cert.fingerprint.clone(),
        });
    }
    if let Some(old) = cert_pins.get(server)
        && !old.is_empty()
        && !old.iter().any(|value| value == &cert.fingerprint)
    {
        return Some(TlsFailure::FingerprintChanged {
            server_id: server.to_owned(),
            old: old.clone(),
            new: cert.fingerprint.clone(),
        });
    }
    None
}

/// A classified control-attempt failure.
struct RunError {
    message: String,
    /// Short, privacy-safe category stored in `ReconnectStatus.reason`.
    reason: &'static str,
    retryable: bool,
}

impl RunError {
    fn transport(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            reason: "控制连接中断",
            retryable: true,
        }
    }

    fn timeout(message: impl Into<String>, reason: &'static str) -> Self {
        Self {
            message: message.into(),
            reason,
            retryable: true,
        }
    }

    fn terminal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            reason: "服务器拒绝或协议不兼容",
            retryable: false,
        }
    }

    fn server_end(message: String) -> Self {
        let retryable = is_retryable_server_end(&message);
        Self {
            message,
            reason: if retryable {
                "旧连接仍占用或服务器暂时不可用"
            } else {
                "服务器要求结束连接"
            },
            retryable,
        }
    }

    fn scrubbed(mut self, address: &str) -> Self {
        self.message = scrub_server_address(address, &self.message);
        self
    }
}

impl From<String> for RunError {
    fn from(message: String) -> Self {
        Self::transport(message)
    }
}

/// Old servers reject a same-UID reconnect while the stale session is still
/// present. During C1 that rejection is retried until the old session expires
/// (or the reconnect budget runs out); other server `End` messages are final.
fn is_retryable_server_end(message: &str) -> bool {
    [
        "已在另一客户端连接",
        "身份验证繁忙",
        "服务器正在关闭",
        "人数已达上限",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

/// Never put the configured server address into logs/status reconnect reasons.
fn scrub_server_address(address: &str, message: &str) -> String {
    let mut out = message.replace(address, "<server>");
    if let Ok(url) = url::Url::parse(address)
        && let Some(host) = url.host_str().filter(|host| !host.is_empty())
    {
        out = out.replace(host, "<server>");
    }
    out
}

/// Last confirmed channel and password, plus a Join whose confirmation is
/// still pending. Passwords stay in memory only and are dropped with Options/
/// this supervisor state; they are never logged.
#[derive(Default)]
struct ResumeChannel {
    channel: Option<(String, String)>,
    pending: Option<(String, String)>,
}

fn own_channel(snapshot: &Snapshot, uid: &str) -> Option<String> {
    snapshot
        .members
        .iter()
        .find(|member| member.uid == uid)
        .map(|member| member.channel.clone())
}

fn default_channel_id<'a>(snapshot: &'a Snapshot, options: &Options) -> Option<&'a str> {
    if options.default_channel.is_empty() {
        return None;
    }
    snapshot
        .channels
        .iter()
        .find(|channel| channel.name == options.default_channel)
        .map(|channel| channel.id.as_str())
}

fn update_resume(resume: &mut ResumeChannel, options: &Options, snapshot: &Snapshot, uid: &str) {
    let Some(own) = own_channel(snapshot, uid) else {
        return;
    };
    if resume
        .pending
        .as_ref()
        .is_some_and(|(pending_id, _)| *pending_id == own)
    {
        let (_, password) = resume.pending.take().expect("pending checked");
        resume.channel = Some((own, password));
        return;
    }
    if resume.channel.as_ref().is_none_or(|(id, _)| *id != own) {
        let password = if default_channel_id(snapshot, options).is_some_and(|id| id == own) {
            options.channel_password.clone()
        } else {
            String::new()
        };
        resume.channel = Some((own, password));
    }
}

struct Attempt<'a> {
    address: &'a str,
    directory: &'a std::path::Path,
    identity: &'a Identity,
    options: &'a Options,
    state: &'a Arc<Mutex<Status>>,
    commands: &'a mut mpsc::Receiver<Value>,
    generation: &'a mut u64,
    resume: &'a mut ResumeChannel,
    policy: &'a ReconnectPolicy,
    events: &'a broadcast::Sender<ConnectionEvent>,
    chat: &'a Arc<ChatRuntime>,
    ws_commands: &'a mut mpsc::UnboundedReceiver<ChatWsCommand>,
    reconnecting: bool,
    budget: Option<Duration>,
}

/// One control WebSocket session: connect, authenticate, restore the channel,
/// then pump events until a failure, stop, or closed command channel.
async fn run_once(ctx: &mut Attempt<'_>) -> Result<(), RunError> {
    let address = ctx.address;
    let directory = ctx.directory;
    let identity = ctx.identity;
    let options = ctx.options;
    let state = ctx.state;
    let commands = &mut *ctx.commands;
    let generation = &mut *ctx.generation;
    let resume = &mut *ctx.resume;
    let policy = ctx.policy;
    let reconnecting = ctx.reconnecting;
    let chat = ctx.chat;
    let ws_commands = &mut *ctx.ws_commands;

    let insecure = address.starts_with("http://");
    let endpoint = control_endpoint(address).map_err(RunError::terminal)?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(150000))
        .max_frame_size(Some(150000));
    let connect_timeout = ctx.budget.map_or(CONNECT_TIMEOUT, |budget| {
        budget.clamp(CONNECT_TIMEOUT / 100, CONNECT_TIMEOUT)
    });
    let handshake_timeout = ctx.budget.map_or(HANDSHAKE_TIMEOUT, |budget| {
        budget.clamp(HANDSHAKE_TIMEOUT / 100, HANDSHAKE_TIMEOUT)
    });
    let disk_cert_pins = if insecure {
        BTreeMap::new()
    } else {
        tls::load_cert_pins(directory).map_err(RunError::terminal)?
    };
    let origin_pins = if insecure {
        BTreeMap::new()
    } else {
        crate::pins::load(directory).map_err(RunError::terminal)?
    };
    let expected_origin_uuid = if insecure {
        None
    } else {
        origin_pins.get(address).cloned()
    };
    // Default first use is one-phase, silent TOFU. Strict first use and every
    // change confirmation remain two-phase: the probe is closed before asking,
    // and the formal connection is pinned to the confirmed (UUID, fingerprint).
    // Manual changes first keep strict pin verification; only after a pin
    // mismatch is detected do we open an un-pinned probe to read the new
    // certificate, then close it before warning. Auto-reconnect never prompts.
    let mut confirmed_trust: Option<(String, String)> = None;
    let mut awaiting_change_probe = false;
    let mut accepted_change = false;
    let mut silent_remember = false;
    let (mut socket, server, nonce, reconnect_supported, tls_cert) = loop {
        let observation = if insecure {
            None
        } else {
            Some(Arc::new(Mutex::new(TlsObservation::default())))
        };
        let connector = if insecure {
            Some(Connector::Plain)
        } else {
            let observation = observation.clone().expect("TLS observation created");
            let (pins, expected) = if let Some((server_id, fingerprint)) = &confirmed_trust {
                (
                    BTreeMap::from([(server_id.clone(), vec![fingerprint.clone()])]),
                    Some(server_id.clone()),
                )
            } else if awaiting_change_probe {
                // The probe has no pins on purpose: it only reads the presented
                // certificate and Challenge. It never sends Auth.
                (BTreeMap::new(), None)
            } else {
                (disk_cert_pins.clone(), expected_origin_uuid.clone())
            };
            let tls_config = tls::client_config(pins, expected.as_deref(), observation)
                .map_err(RunError::terminal)?;
            Some(Connector::Rustls(tls_config))
        };
        let connect_result = timeout(
            connect_timeout,
            connect_async_tls_with_config(endpoint.clone(), Some(config), true, connector),
        )
        .await
        .map_err(|_| RunError::timeout("连接超时", "连接服务器超时"))?;
        let (mut socket, _) = match connect_result {
            Ok(value) => value,
            Err(error) => {
                if let Some(observation) = &observation {
                    let failure = observation
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .failure
                        .clone();
                    if let Some(failure) = failure {
                        if reconnecting {
                            let changed = emit_identity_change(ctx.events, &failure);
                            return Err(RunError::terminal(if changed {
                                format!(
                                    "自动重连已终止，未自动接受变更、未修改记录：{} 请手动重新连接并按警告确认。",
                                    failure.message()
                                )
                            } else {
                                failure.message()
                            }));
                        }
                        if confirmed_trust.is_some() {
                            return Err(RunError::terminal(if is_identity_change(&failure) {
                                format!(
                                    "确认后建立正式连接时服务器身份再次变化，未发送登录信息、未更新记录：{}",
                                    failure.message()
                                )
                            } else {
                                failure.message()
                            }));
                        }
                        if !awaiting_change_probe && is_identity_change(&failure) {
                            awaiting_change_probe = true;
                            edit(state, |status| {
                                status.message = format!(
                                    "检测到服务器身份变化，正在重新获取证书以供确认：{}",
                                    failure.message()
                                );
                            });
                            continue;
                        }
                        return Err(RunError::terminal(failure.message()));
                    }
                }
                return Err(RunError::transport(format!(
                    "无法连接，请检查地址、HTTPS 协议及服务器证书：{error}"
                )));
            }
        };

        let challenge = timeout(handshake_timeout, receive(&mut socket))
            .await
            .map_err(|_| RunError::timeout("身份验证超时", "身份验证超时"))??;
        let server = challenge["server"]
            .as_str()
            .filter(|server| !server.is_empty() && server.len() <= 64)
            .ok_or_else(|| RunError::terminal("服务器身份无效"))?
            .to_owned();
        let nonce = challenge["nonce"]
            .as_str()
            .ok_or_else(|| RunError::terminal("服务器挑战无效"))?
            .to_owned();
        if challenge["type"] != "challenge"
            || challenge["version"] != 1
            || STANDARD
                .decode(&nonce)
                .map_or(true, |bytes| bytes.len() != 32)
        {
            return Err(RunError::terminal("服务器协议不兼容"));
        }
        let password_required = challenge["password_required"]
            .as_bool()
            .ok_or_else(|| RunError::terminal("服务器密码状态无效"))?;
        let channel_password_required = challenge["channel_password_required"]
            .as_bool()
            .ok_or_else(|| RunError::terminal("频道密码状态无效"))?;
        let chat_history = challenge["chat_history"].as_bool() == Some(true);
        let reconnect_supported = challenge["reconnect"].as_bool() == Some(true);
        edit(state, |status| {
            status.password_required = password_required;
            status.channel_password_required = channel_password_required;
            status.chat_history = chat_history;
        });
        if (password_required && options.password.is_empty())
            || (channel_password_required && options.channel_password.is_empty())
        {
            return Err(RunError::terminal("请输入连接密码"));
        }
        let mut tls_cert: Option<tls::CertInfo> = None;
        if insecure {
            crate::pins::pin(directory, address, &server, false).map_err(RunError::terminal)?;
        } else {
            let observation = observation.as_ref().expect("TLS observation created");
            let cert = observation
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .cert
                .clone()
                .ok_or_else(|| RunError::terminal("TLS 服务器证书信息缺失"))?;
            if cert.server_id != server {
                let old = confirmed_trust
                    .as_ref()
                    .map(|(_, fingerprint)| vec![fingerprint.clone()])
                    .or_else(|| {
                        expected_origin_uuid
                            .as_ref()
                            .and_then(|expected| disk_cert_pins.get(expected))
                            .cloned()
                    })
                    .or_else(|| disk_cert_pins.get(&server).cloned())
                    .unwrap_or_default();
                return Err(RunError::terminal(format!(
                    "服务器证书 SAN UUID 与 Challenge 不一致：证书 {}（新指纹：{}）/ 挑战 {}；旧指纹：{}；已拒绝连接，未自动替换 pin。",
                    cert.server_id,
                    cert.fingerprint,
                    server,
                    if old.is_empty() {
                        "无已保存指纹".to_owned()
                    } else {
                        old.join("、")
                    }
                )));
            }
            if confirmed_trust.is_some() {
                // Formal connection after explicit confirmation: the verifier
                // was pinned to the accepted identity, and the challenge UUID
                // was checked against the certificate above.
                tls_cert = Some(cert);
            } else {
                let change = classify_identity_change(
                    expected_origin_uuid.as_deref(),
                    &disk_cert_pins,
                    &server,
                    &cert,
                );
                if reconnecting {
                    if let Some(failure) = &change {
                        let _ = emit_identity_change(ctx.events, failure);
                        return Err(RunError::terminal(format!(
                            "自动重连已终止，未自动接受变更、未修改记录：{} 请手动重新连接并按警告确认。",
                            failure.message()
                        )));
                    }
                } else if let Some(failure) = &change {
                    awaiting_change_probe = false;
                    let prompt = prompt_for_change(failure)
                        .ok_or_else(|| RunError::terminal(failure.message()))?;
                    match &options.trust_confirm {
                        Some(confirm) => {
                            let accepted = confirm_after_closing_probe(
                                socket,
                                confirm,
                                prompt,
                                state,
                                options.trust_confirm_timeout,
                                format!(
                                    "等待确认服务器身份变化：{}（确认前不会登录，等待不计入连接超时）",
                                    cert.fingerprint
                                ),
                            )
                            .await?;
                            if !accepted {
                                return Err(RunError::terminal(format!(
                                    "未确认服务器身份变化（新指纹：{}），已取消连接；未登录、未发送登录信息、未保存 pin、未修改记录",
                                    cert.fingerprint
                                )));
                            }
                            confirmed_trust = Some((server.clone(), cert.fingerprint.clone()));
                            accepted_change = true;
                            edit(state, |status| {
                                status.message =
                                    "已确认服务器身份变化，正在用新指纹建立正式连接并登录".into();
                            });
                            continue;
                        }
                        None => {
                            return Err(RunError::terminal(format!(
                                "服务器身份已改变（新指纹：{}）；需要明确确认，但当前客户端未提供确认回调；已拒绝连接，未登录、未发送登录信息、未修改 pin 记录",
                                cert.fingerprint
                            )));
                        }
                    }
                }
                awaiting_change_probe = false;
                let stored_fps = disk_cert_pins.get(&server).cloned().unwrap_or_default();
                let needs_new_trust = expected_origin_uuid.is_none() || stored_fps.is_empty();
                if let Some(preset) = options.trust_fingerprint.as_deref()
                    && preset != cert.fingerprint
                {
                    return Err(RunError::terminal(format!(
                        "--trust-fingerprint 不匹配：期望 {preset}，服务器 {server} 的证书指纹为 {}；已拒绝连接，未发送认证",
                        cert.fingerprint
                    )));
                }
                if needs_new_trust {
                    if reconnecting {
                        return Err(RunError::terminal(format!(
                            "重连时服务器证书指纹尚未确认（{}，{server}）；已终止，不自动重试，也不弹确认",
                            cert.fingerprint
                        )));
                    }
                    if options.confirm_new_servers && options.trust_fingerprint.is_none() {
                        let prompt = TrustPrompt {
                            kind: TrustPromptKind::ConfirmNewServer,
                            server_id: server.clone(),
                            fingerprint: cert.fingerprint.clone(),
                            previous_fingerprints: stored_fps.clone(),
                            old_server_id: None,
                        };
                        match &options.trust_confirm {
                            Some(confirm) => {
                                let accepted = confirm_after_closing_probe(
                                    socket,
                                    confirm,
                                    prompt,
                                    state,
                                    options.trust_confirm_timeout,
                                    format!(
                                        "等待确认服务器证书指纹：{}（确认前不会登录，等待不计入连接超时）",
                                        cert.fingerprint
                                    ),
                                )
                                .await?;
                                if !accepted {
                                    return Err(RunError::terminal(format!(
                                        "未确认服务器证书指纹（{}），已取消连接；未登录、未发送登录信息，也未保存 pin",
                                        cert.fingerprint
                                    )));
                                }
                                confirmed_trust = Some((server.clone(), cert.fingerprint.clone()));
                                edit(state, |status| {
                                    status.message =
                                        "已确认服务器证书指纹，正在建立正式连接并登录".into();
                                });
                                continue;
                            }
                            None => {
                                return Err(RunError::terminal(format!(
                                    "首次连接需要确认服务器证书指纹：{}（服务器 {server}）；请交互确认，或使用 --trust-fingerprint 预置；未登录、未发送登录信息",
                                    cert.fingerprint
                                )));
                            }
                        }
                    } else {
                        silent_remember = true;
                    }
                }
                tls_cert = Some(cert);
            }
        }
        break (socket, server, nonce, reconnect_supported, tls_cert);
    };
    let send_reconnect = reconnecting && reconnect_supported;

    let mut auth = json!({
        "type": "auth",
        "version": 1,
        "audience": address,
        "public_key": identity.public,
        "signature": identity.sign(&server, &nonce, address),
        "nickname": options.nickname,
        "password": options.password,
        "channel_password": options.channel_password,
    });
    if send_reconnect {
        auth["reconnect"] = json!(true);
    }
    let handshake = async {
        send(&mut socket, auth).await?;
        let welcome = receive(&mut socket).await?;
        if welcome["type"] == "end" {
            return Err(RunError::server_end(
                welcome["message"]
                    .as_str()
                    .unwrap_or("身份验证失败")
                    .to_owned(),
            ));
        }
        if welcome["type"] != "welcome"
            || welcome["uid"] != identity.uid
            || welcome["server"] != server
        {
            return Err(RunError::terminal("服务器身份验证响应无效"));
        }
        let snapshot =
            parse_snapshot(&welcome["snapshot"], &identity.uid).map_err(RunError::terminal)?;
        let session_token = welcome
            .get("session")
            .and_then(Value::as_str)
            .filter(|value| crate::chat::valid_session_token(value))
            .map(str::to_owned);
        // New pins are only persisted after a valid Welcome. An accepted
        // change uses the explicit replacement path and writes the certificate
        // pin before rebinding the origin. Ordinary reconnect with existing
        // pins stays a byte-for-byte no-op.
        if accepted_change {
            let cert = tls_cert
                .as_ref()
                .ok_or_else(|| RunError::terminal("TLS 服务器证书信息缺失"))?;
            tls::replace_cert_pin(directory, &server, &cert.fingerprint)
                .map_err(RunError::terminal)?;
            crate::pins::pin_after_confirmation(directory, address, &server)
                .map_err(RunError::terminal)?;
        } else {
            if let Some(cert) = &tls_cert {
                tls::remember_cert_pin(directory, &server, &cert.fingerprint)
                    .map_err(RunError::terminal)?;
            }
            crate::pins::pin(directory, address, &server, true).map_err(RunError::terminal)?;
            if silent_remember
                && let Some(notice) = &options.trust_notice
                && let Some(cert) = &tls_cert
            {
                notice(cert);
            }
        }
        Ok::<(Snapshot, String, bool, Option<String>), RunError>((
            snapshot,
            server,
            send_reconnect,
            session_token,
        ))
    };
    let (snapshot, server, takeover, session_token) = timeout(handshake_timeout, handshake)
        .await
        .map_err(|_| RunError::timeout("身份验证超时", "身份验证超时"))??;

    let next_generation = generation.wrapping_add(1);
    *generation = next_generation;
    let first_connect = next_generation == 1;
    edit(state, |status| {
        status.phase = "connected".into();
        status.message = if first_connect {
            "已连接服务器".into()
        } else {
            "已重新连接服务器".into()
        };
        status.snapshot = Some(snapshot.clone());
        status.uid = identity.uid.clone();
        status.server_id = server.clone();
        status.voice_endpoint = None;
        status.generation = next_generation;
        status.reconnect = None;
    });
    ctx.chat
        .set_connected(next_generation, session_token, server.clone());
    update_resume(resume, options, &snapshot, &identity.uid);

    let mut counter = 0u64;
    let mut pending: HashMap<String, PendingKind> = HashMap::new();
    let mut expected_join: Option<(String, String)> = None;
    let mut chat_notified = false;
    // A reconnect takeover inherits the old session's controls/voice flags;
    // do not send the first-connect `controls{false,false}` in that case.
    if !takeover {
        counter += 1;
        pending.insert(counter.to_string(), PendingKind::Legacy);
        send(
            &mut socket,
            json!({"type":"controls","request":counter.to_string(),"send":false,"receive":false}),
        )
        .await?;
    }

    // Restore the last confirmed channel (or the bookmark's default channel) on
    // every new control connection. Same-channel Join is an idempotent no-op.
    let own = own_channel(&snapshot, &identity.uid);
    let mut target = None;
    if let Some((id, password)) = resume.channel.clone()
        && snapshot.channels.iter().any(|channel| channel.id == id)
    {
        target = Some((id, password));
    }
    if target.is_none()
        && let Some(channel) = snapshot
            .channels
            .iter()
            .find(|channel| channel.name == options.default_channel)
    {
        target = Some((channel.id.clone(), options.channel_password.clone()));
    }
    if let Some((id, password)) = target {
        if own.as_deref() != Some(id.as_str()) {
            counter += 1;
            pending.insert(counter.to_string(), PendingKind::Legacy);
            expected_join = Some((counter.to_string(), id.clone()));
            send(
                &mut socket,
                json!({"type":"join","request":counter.to_string(),"channel":id,"password":password}),
            )
            .await?;
            resume.pending = Some((id, password));
        } else {
            resume.channel = Some((id, password));
        }
    }
    if expected_join.is_none() {
        chat.mark_ready(next_generation);
        chat.notify(ChatNotice::Connected);
        chat_notified = true;
    }

    let ping_every = Duration::from_millis(policy.control_ping_ms.max(10));
    let ping_timeout = Duration::from_millis(policy.control_timeout_ms.max(1));
    let mut ping = tokio::time::interval_at(Instant::now() + ping_every, ping_every);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_server_activity = Instant::now();
    let mut awaiting_chat: Option<u64> = None;
    loop {
        let command = tokio::select! {
            _ = ping.tick() => {
                if last_server_activity.elapsed() >= ping_timeout {
                    return Err(RunError::timeout(
                        format!(
                            "服务器保活响应超时（{} ms 无响应）",
                            policy.control_timeout_ms
                        ),
                        "保活超时（15 s 无响应）",
                    ));
                }
                Some(json!({"type":"ping"}))
            },
            command = commands.recv() => command,
            chat_command = ws_commands.recv() => {
                let Some(chat_command) = chat_command else {
                    chat.clear_session();
                    chat.notify(ChatNotice::Disconnected);
                    return Ok(());
                };
                // Commands produced for an older generation must never be
                // replayed on a fresh session.
                if chat_command.generation != *generation {
                    continue;
                }
                if pending.len() >= 16 {
                    chat.notify(ChatNotice::WsResponse(json!({
                        "type": "result",
                        "request": chat_command.id,
                        "ok": false,
                        "message": "服务器请求未完成，请稍后重试"
                    })));
                    continue;
                }
                let id = chat_command.id;
                let mut command = chat_command.command;
                command["request"] = json!(id);
                pending.insert(id, PendingKind::Chat);
                if let Err(error) = send(&mut socket, command).await {
                    return Err(RunError::transport(error));
                }
                continue;
            },
            event = receive(&mut socket) => {
                let event = event.map_err(RunError::transport)?;
                last_server_activity = Instant::now();
                match event["type"].as_str() {
                    Some("snapshot") => {
                        let next = parse_snapshot(&event["snapshot"], &identity.uid)
                            .map_err(RunError::terminal)?;
                        update_resume(resume, options, &next, &identity.uid);
                        edit(state, |status| {
                            let previous_channel = status.channel_id().to_owned();
                            status.snapshot = Some(next);
                            if previous_channel != status.channel_id() {
                                status.messages = Arc::default();
                            }
                        });
                        chat.notify(ChatNotice::Snapshot);
                        if let Some((_, target)) = expected_join.clone() {
                            let current = state
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .channel_id()
                                .to_owned();
                            if current == target {
                                chat.mark_ready(*generation);
                                if !chat_notified {
                                    chat.notify(ChatNotice::Connected);
                                    chat_notified = true;
                                }
                                expected_join = None;
                            }
                        }
                    }
                    Some("text") => {
                        if let Ok(message) = serde_json::from_value::<TextMessage>(event.clone()) {
                            edit(state, |status| {
                                if message.channel == status.channel_id()
                                    && !status.channel_id().is_empty()
                                {
                                    const MESSAGE_LIMIT: usize = 200;
                                    let messages = Arc::make_mut(&mut status.messages);
                                    if messages.len() == MESSAGE_LIMIT {
                                        messages.pop_front();
                                    }
                                    messages.push_back(message);
                                }
                            });
                        }
                        chat.notify(ChatNotice::Event(event.clone()));
                    }
                    Some("server_text" | "attachment") => {
                        chat.notify(ChatNotice::Event(event.clone()));
                    }
                    Some("end") => {
                        return Err(RunError::server_end(
                            event["message"]
                                .as_str()
                                .unwrap_or("服务器已断开")
                                .to_owned(),
                        ));
                    }
                    Some("result") => {
                        let id = event["request"]
                            .as_str()
                            .ok_or_else(|| RunError::terminal("请求响应无效"))?;
                        let kind = pending
                            .remove(id)
                            .ok_or_else(|| RunError::terminal("服务器响应请求标识无效"))?;
                        let ok = event["ok"] == true;
                        if kind == PendingKind::Chat {
                            chat.notify(ChatNotice::WsResponse(event.clone()));
                        } else {
                            edit(state, |status| {
                                if let Some(chat_id) = awaiting_chat
                                    .filter(|number: &u64| number.to_string() == id)
                                {
                                    awaiting_chat = None;
                                    status.chat_reply = Some((chat_id, ok));
                                }
                                if !ok {
                                    status.message = event["message"]
                                        .as_str()
                                        .unwrap_or("操作被拒绝")
                                        .into();
                                }
                            });
                            if let Some((join_id, target)) = expected_join.clone()
                                && join_id == id
                            {
                                let current = state
                                    .lock()
                                    .unwrap_or_else(|error| error.into_inner())
                                    .channel_id()
                                    .to_owned();
                                if !ok || current == target {
                                    chat.mark_ready(*generation);
                                    if !chat_notified {
                                        chat.notify(ChatNotice::Connected);
                                        chat_notified = true;
                                    }
                                    expected_join = None;
                                }
                            }
                            chat.notify(ChatNotice::Snapshot);
                        }
                    }
                    Some("history") => {
                        if let Some(id) = event["request"].as_str()
                            && pending.get(id) == Some(&PendingKind::Chat)
                        {
                            chat.notify(ChatNotice::WsResponse(event.clone()));
                        }
                    }
                    Some("notice") => edit(state, |status| {
                        status.message = event["message"]
                            .as_str()
                            .unwrap_or("服务器通知")
                            .into();
                    }),
                    Some("voice_endpoint") => {
                        if let Ok(endpoint) =
                            serde_json::from_value::<VoiceEndpoint>(event.clone())
                        {
                            edit(state, |status| status.voice_endpoint = Some(endpoint));
                        }
                    }
                    Some("challenge" | "welcome") | None => {
                        return Err(RunError::terminal("服务器连接状态无效"));
                    }
                    Some(_) => {}
                }
                continue;
            }
        };
        let Some(mut command) = command else {
            return Ok(());
        };
        if command["type"] == "voice" {
            edit(state, |status| status.voice_endpoint = None);
        }
        if command["type"] == "join"
            && let Some(channel) = command["channel"].as_str()
        {
            let password = command["password"].as_str().unwrap_or("").to_owned();
            resume.pending = Some((channel.to_owned(), password));
        }
        if pending.len() >= 16 {
            return Err(RunError::terminal("服务器请求未完成，已停止连接"));
        }
        counter += 1;
        let request = counter.to_string();
        if command["type"] == "text" {
            // The draft is scoped locally. The server derives the target from this session.
            let channel = command
                .as_object_mut()
                .and_then(|fields| fields.remove("channel"));
            let current = state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .channel_id()
                .to_owned();
            if channel.as_ref().and_then(Value::as_str) != Some(current.as_str())
                || current.is_empty()
            {
                edit(state, |status| {
                    status.chat_reply = Some((counter, false));
                    status.message = "频道已切换，消息未发送".into();
                });
                continue;
            }
            awaiting_chat = Some(counter);
        }
        command["request"] = request.clone().into();
        pending.insert(request, PendingKind::Legacy);
        send(&mut socket, command)
            .await
            .map_err(RunError::transport)?;
    }
}

fn set_reconnecting_status(
    state: &Mutex<Status>,
    attempt: u32,
    elapsed: Duration,
    next_delay_ms: u64,
    reason: &str,
) {
    edit(state, |status| {
        status.phase = "reconnecting".into();
        status.message = format!(
            "重连中（第 {attempt} 次，已 {:.1} s）",
            elapsed.as_secs_f64()
        );
        status.voice_endpoint = None;
        status.reconnect = Some(ReconnectStatus {
            attempt,
            elapsed_ms: elapsed.as_millis() as u64,
            next_delay_ms,
            reason: reason.to_owned(),
        });
    });
}

struct WorkerShared {
    state: Arc<Mutex<Status>>,
    events: broadcast::Sender<ConnectionEvent>,
    chat: Arc<ChatRuntime>,
    ws_commands: mpsc::UnboundedReceiver<ChatWsCommand>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    Legacy,
    Chat,
}

async fn supervisor(
    directory: PathBuf,
    options: Options,
    shared: WorkerShared,
    stop: CancellationToken,
    mut commands: mpsc::Receiver<Value>,
    protection: &'static dyn KeyProtection,
    policy: ReconnectPolicy,
) -> Result<(), String> {
    let WorkerShared {
        state,
        events,
        chat,
        mut ws_commands,
    } = shared;
    if let Err(error) = policy.validate() {
        return Err(format!("重连参数无效：{error}"));
    }
    let address = validated_origin(&options)?;
    let identity = Identity::load(&directory, protection)?;
    edit(&state, |status| status.uid = identity.uid.clone());
    let mut generation = 0u64;
    let mut resume = ResumeChannel::default();
    let mut ever_connected = false;
    let mut reconnect_started: Option<Instant> = None;
    let mut attempt: u32 = 0;
    let mut reason = String::new();
    loop {
        if stop.is_cancelled() {
            return Ok(());
        }
        // Wait before every reconnect attempt. The first one follows the
        // initial 1 s delay; subsequent delays come from the 1/2/4/5 s policy.
        if let Some(start) = reconnect_started {
            let total = Duration::from_millis(policy.total_timeout_ms);
            let elapsed = start.elapsed();
            if elapsed >= total {
                return Err(format!(
                    "重连超时（已 {:.1} s，共 {} 次）：{reason}",
                    elapsed.as_secs_f64(),
                    attempt.saturating_sub(1)
                ));
            }
            let remaining = total.saturating_sub(elapsed);
            let delay = policy.delay_ms(attempt).min(remaining.as_millis() as u64);
            set_reconnecting_status(&state, attempt, elapsed, delay, &reason);
            tokio::select! {
                _ = stop.cancelled() => return Ok(()),
                _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
            }
            if stop.is_cancelled() {
                return Ok(());
            }
            while commands.try_recv().is_ok() {}
            let elapsed = start.elapsed();
            set_reconnecting_status(&state, attempt, elapsed, 0, &reason);
        }
        let budget = reconnect_started.map(|start| {
            Duration::from_millis(policy.total_timeout_ms).saturating_sub(start.elapsed())
        });
        let before = generation;
        let mut attempt_ctx = Attempt {
            address: &address,
            directory: &directory,
            identity: &identity,
            options: &options,
            state: &state,
            commands: &mut commands,
            generation: &mut generation,
            resume: &mut resume,
            policy: &policy,
            events: &events,
            chat: &chat,
            ws_commands: &mut ws_commands,
            reconnecting: reconnect_started.is_some(),
            budget,
        };
        let result = tokio::select! {
            _ = stop.cancelled() => {
                chat.clear_session();
                chat.notify(ChatNotice::Disconnected);
                return Ok(());
            }
            result = run_once(&mut attempt_ctx) => result,
        };
        chat.clear_session();
        chat.notify(ChatNotice::Disconnected);
        let connected_this_attempt = generation > before;
        match result {
            Ok(()) => return Ok(()),
            Err(error) => {
                if connected_this_attempt {
                    ever_connected = true;
                    reconnect_started = None;
                    attempt = 0;
                    reason.clear();
                }
                if !ever_connected || !policy.enabled || !error.retryable {
                    return Err(error.scrubbed(&address).message);
                }
                if reconnect_started.is_none() {
                    reconnect_started = Some(Instant::now());
                    attempt = 1;
                    reason = error.reason.to_owned();
                } else {
                    attempt = attempt.saturating_add(1);
                }
                let elapsed = reconnect_started.map_or(Duration::ZERO, |start| start.elapsed());
                if elapsed >= Duration::from_millis(policy.total_timeout_ms) {
                    return Err(format!(
                        "重连超时（已 {:.1} s，共 {} 次）：{reason}",
                        elapsed.as_secs_f64(),
                        attempt.saturating_sub(1)
                    ));
                }
                let remaining =
                    Duration::from_millis(policy.total_timeout_ms).saturating_sub(elapsed);
                let delay = policy.delay_ms(attempt).min(remaining.as_millis() as u64);
                set_reconnecting_status(&state, attempt, elapsed, delay, &reason);
            }
        }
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
        Self::start_with_policy(directory, options, protection, ReconnectPolicy::default())
    }

    /// Like [`Self::start_with`], with an explicit reconnect policy. Initial
    /// connection failures are not retried; automatic reconnect starts only
    /// after the first successful Welcome.
    pub fn start_with_policy(
        directory: PathBuf,
        options: Options,
        protection: &'static dyn KeyProtection,
        policy: ReconnectPolicy,
    ) -> Result<Self, String> {
        let origin = validated_origin(&options)?;
        let insecure = origin.starts_with("http://");
        if options.nickname.trim().is_empty() || options.nickname.chars().count() > 64 {
            return Err("请输入有效昵称".into());
        }
        policy
            .validate()
            .map_err(|error| format!("重连参数无效：{error}"))?;
        if let Some(server_id) = options.reset_pin.as_deref() {
            tls::reset_pin(&directory, server_id)?;
        }
        let state = Arc::new(Mutex::new(Status::default()));
        let cancel = CancellationToken::new();
        let (commands, receiver) = mpsc::channel(8);
        let (events, _) = broadcast::channel(32);
        let (ws_commands, ws_receiver) = mpsc::unbounded_channel();
        let chat = Arc::new(ChatRuntime::new(
            state.clone(),
            cancel.clone(),
            directory.clone(),
            origin,
            insecure,
            ws_commands,
        ));
        let worker_state = state.clone();
        let connection_chat = chat.clone();
        let worker_chat = chat.clone();
        let worker_shared = WorkerShared {
            state: state.clone(),
            events: events.clone(),
            chat,
            ws_commands: ws_receiver,
        };
        let stop = cancel.clone();
        thread::Builder::new()
            .name("ycall-control".into())
            .spawn(move || {
                let result = run_worker(
                    directory,
                    options,
                    worker_shared,
                    stop,
                    receiver,
                    protection,
                    policy,
                );
                edit(&worker_state, |status| {
                    status.phase = "disconnected".into();
                    status.snapshot = None;
                    status.voice_endpoint = None;
                    status.reconnect = None;
                    status.message = result.err().unwrap_or_else(|| "已断开服务器".into());
                });
                worker_chat.clear_session();
                worker_chat.notify(ChatNotice::Disconnected);
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            state,
            cancel,
            commands,
            events,
            chat: connection_chat,
        })
    }

    /// Start (or return) the chat subsystem for this control session. The chat
    /// runtime shares the authenticated WebSocket session and its in-memory
    /// token; it does not open a second WebSocket.
    pub fn chat(&self) -> ChatHandle {
        self.chat.start(ChatOptions::recommended())
    }

    /// Like [`Self::chat`] with explicit page/catch-up options. Only the first
    /// call configures the runtime; later calls return the existing handle.
    pub fn chat_with_options(&self, options: ChatOptions) -> ChatHandle {
        self.chat.start(options)
    }

    /// Subscribe to background connection events. Auto-reconnect identity
    /// changes are delivered here; manual changes use the confirmation
    /// callback instead. Use `try_recv` from a UI polling loop or `recv` from
    /// an async task. Events carry full UUID/fingerprint values and no address.
    pub fn subscribe(&self) -> broadcast::Receiver<ConnectionEvent> {
        self.events.subscribe()
    }

    pub fn status_since(&self, revision: u64) -> Option<Status> {
        let status = self.state.lock().unwrap_or_else(|error| error.into_inner());
        (status.revision != revision).then(|| status.clone())
    }

    pub fn send(&self, command: Command) -> Result<(), String> {
        {
            let status = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if status.phase == "reconnecting" {
                return Err("正在重连，请稍后".into());
            }
            if status.phase == "disconnected" {
                return Err("服务器已断开".into());
            }
        }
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
    shared: WorkerShared,
    stop: CancellationToken,
    receiver: mpsc::Receiver<Value>,
    protection: &'static dyn KeyProtection,
    policy: ReconnectPolicy,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(2)
        .build()
        .map_err(|error| error.to_string())?;
    let result = runtime.block_on(supervisor(
        directory, options, shared, stop, receiver, protection, policy,
    ));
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

    fn temp_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[test]
    fn default_control_port_is_uncommon_and_not_retired() {
        const RETIRED_DEFAULTS: [u16; 2] = [443, 3040];
        assert_eq!(DEFAULT_CONTROL_PORT, 21847);
        assert!(!RETIRED_DEFAULTS.contains(&DEFAULT_CONTROL_PORT));
    }

    #[test]
    fn origin_and_endpoint_use_default_control_port_only_when_port_is_omitted() {
        let port = temp_port();
        let default_origin = format!("https://voice.example:{DEFAULT_CONTROL_PORT}");
        assert_eq!(origin("voice.example").unwrap(), default_origin);
        assert_eq!(
            control_endpoint(&default_origin).unwrap(),
            format!("wss://voice.example:{DEFAULT_CONTROL_PORT}/api/ycall/ws")
        );
        assert_eq!(
            origin("127.0.0.1").unwrap(),
            format!("https://127.0.0.1:{DEFAULT_CONTROL_PORT}")
        );
        assert_eq!(origin("wss://voice.example").unwrap(), default_origin);

        let explicit = format!("https://voice.example:{port}");
        assert_eq!(origin(&format!("voice.example:{port}")).unwrap(), explicit);
        assert_eq!(
            control_endpoint(&explicit).unwrap(),
            format!("wss://voice.example:{port}/api/ycall/ws")
        );
        let explicit_ip = format!("https://127.0.0.1:{port}");
        assert_eq!(origin(&format!("127.0.0.1:{port}")).unwrap(), explicit_ip);
        assert_eq!(
            control_endpoint(&explicit_ip).unwrap(),
            format!("wss://127.0.0.1:{port}/api/ycall/ws")
        );

        // An explicit scheme-default port is preserved as port 443 by omission
        // from the canonical origin; it must not be replaced by 21847.
        assert_eq!(
            origin("voice.example:443").unwrap(),
            "https://voice.example"
        );
        assert_eq!(
            origin("https://voice.example:443").unwrap(),
            "https://voice.example"
        );
        let explicit_443 = control_endpoint("https://voice.example").unwrap();
        assert_eq!(explicit_443, "wss://voice.example/api/ycall/ws");
        assert!(!explicit_443.contains(&DEFAULT_CONTROL_PORT.to_string()));

        assert_eq!(
            origin("http://127.0.0.1").unwrap(),
            format!("http://127.0.0.1:{DEFAULT_CONTROL_PORT}")
        );
        assert!(is_loopback_origin(&format!(
            "http://127.0.0.1:{DEFAULT_CONTROL_PORT}"
        )));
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
        let address = format!("127.0.0.1:{}", temp_port());
        for protocol in [1u8, 2u8] {
            let endpoint: VoiceEndpoint = serde_json::from_value(json!({
                "type": "voice_endpoint",
                "request": "7",
                "voice": "d93821eb-6aa4-4219-acdc-c51ddea79a85",
                "protocol": protocol,
                "address": address,
                "server_key": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                "max_datagram": 1200,
                "max_opus": 960
            }))
            .unwrap();
            assert_eq!(endpoint.request, "7");
            assert_eq!(endpoint.protocol, protocol);
            assert_eq!(endpoint.address, address);
            assert_eq!(endpoint.max_datagram, 1200);
            assert_eq!(endpoint.max_opus, 960);
        }
    }

    #[test]
    fn old_session_duplicate_rejections_are_retried_but_kicks_are_terminal() {
        assert!(is_retryable_server_end(
            "此身份已在另一客户端连接，请先断开原连接"
        ));
        assert!(is_retryable_server_end("身份验证繁忙，请重新连接"));
        assert!(is_retryable_server_end("服务器正在关闭"));
        assert!(is_retryable_server_end("服务器人数已达上限（20 人）"));
        assert!(!is_retryable_server_end("此身份已被服务器封禁"));
        assert!(!is_retryable_server_end("服务器密码已更改，请重新连接"));
        assert!(!is_retryable_server_end("频道配置已改变，请重新连接"));
        assert!(!is_retryable_server_end("客户端请求队列已满，连接已结束"));
        assert!(!RunError::server_end("此身份已被服务器封禁".into()).retryable);
        assert!(RunError::server_end("此身份已在另一客户端连接".into()).retryable);
        assert!(!RunError::terminal("服务器协议不兼容").retryable);
        assert!(RunError::transport("socket reset").retryable);
    }

    #[test]
    fn server_address_is_scrubbed_from_error_text() {
        let address = "http://voice.example.test";
        let message = format!("无法连接 {address} (ws://voice.example.test/api/ycall/ws): refused");
        let scrubbed = scrub_server_address(address, &message);
        assert!(!scrubbed.contains("voice.example.test"));
        assert!(scrubbed.contains("<server>"));
        assert_eq!(scrub_server_address(address, "plain error"), "plain error");
    }

    #[test]
    fn resume_channel_tracks_confirmed_join_and_clears_pending_on_snapshot() {
        let mut resume = ResumeChannel::default();
        let options = Options {
            address: "http://127.0.0.1".into(),
            nickname: "me".into(),
            password: String::new(),
            channel_password: "pw".into(),
            default_channel: "Text".into(),
            allow_insecure: false,
            trust_fingerprint: None,
            reset_pin: None,
            trust_confirm: None,
            trust_confirm_timeout: tls::DEFAULT_TRUST_CONFIRM_TIMEOUT,
            confirm_new_servers: false,
            trust_notice: None,
        };
        let snapshot = parse_snapshot(&valid_snapshot(), &uid()).unwrap();
        update_resume(&mut resume, &options, &snapshot, &uid());
        assert_eq!(
            resume.channel,
            Some(("text".to_owned(), "pw".to_owned())),
            "default channel password is retained in memory"
        );
        resume.pending = Some(("voice".to_owned(), "voicepw".to_owned()));
        let mut value = valid_snapshot();
        value["members"][0]["channel"] = json!("voice");
        let snapshot = parse_snapshot(&value, &uid()).unwrap();
        update_resume(&mut resume, &options, &snapshot, &uid());
        assert_eq!(
            resume.channel,
            Some(("voice".to_owned(), "voicepw".to_owned()))
        );
        assert!(resume.pending.is_none());
    }
}
