//! Chat runtime: owns timelines, the private session token copy and pinned
//! attachment HTTP transfers. A dedicated thread/runtime means GPUI and the CLI
//! only await runtime-agnostic oneshot/wait futures or poll snapshots.
use super::ChatError;
use super::{
    CancelReason, SessionSlot, TransferRegistry, TransferState,
    error::from_server_message,
    http::{PREVIEW_MAX_BYTES, PinnedHttp, parse_attachment_info, validate_attachment_name},
    state::{CatchUpOutcome, NewMessage, Timeline},
    types::{
        AttachmentBytes, AttachmentInfo, AttachmentKind, AttachmentLimits, AttachmentUpload,
        ChatCapabilities, ChatOptions, ChatScope, ChatSnapshot, DownloadTarget, DownloadedFile,
        HistoryCursor, HistoryPage, SendReceipt, TimelineStatus, TransferPhase, UploadProgress,
        UploadedAttachment,
    },
    valid_session_token,
};
use crate::connection::Status;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use tokio::{
    sync::{Notify, mpsc, oneshot},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const WS_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Runtime services shared with the control worker. The control worker updates
/// the token slot and pushes protocol notices; it never reads timelines.
pub(crate) struct ChatRuntime {
    state: Arc<Mutex<Status>>,
    cancel: CancellationToken,
    directory: PathBuf,
    origin: String,
    insecure: bool,
    session: Arc<Mutex<SessionSlot>>,
    active: AtomicBool,
    ready_generation: std::sync::atomic::AtomicU64,
    notice_tx: Mutex<Option<mpsc::UnboundedSender<ChatNotice>>>,
    command_tx: Mutex<Option<mpsc::UnboundedSender<ChatCommand>>>,
    snapshot: Arc<Mutex<ChatSnapshot>>,
    started: Mutex<Option<thread::JoinHandle<()>>>,
    ws_tx: mpsc::UnboundedSender<ChatWsCommand>,
    transfers: Arc<TransferRegistry>,
}

/// Private notice from the control worker.
pub(crate) enum ChatNotice {
    Connected,
    Snapshot,
    Event(Value),
    WsResponse(Value),
    Disconnected,
}

/// A chat-originated WS command. The worker assigns no request id (the chat
/// actor does) and only forwards Result/History responses while this request is
/// pending.
pub(crate) struct ChatWsCommand {
    pub(crate) id: String,
    pub(crate) generation: u64,
    pub(crate) command: Value,
}

enum ChatCommand {
    WaitLoaded {
        scope: ChatScope,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    LoadOlder {
        scope: ChatScope,
        reply: oneshot::Sender<Result<HistoryPage, ChatError>>,
    },
    Refresh {
        scope: ChatScope,
        reply: oneshot::Sender<Result<HistoryPage, ChatError>>,
    },
    SendText {
        scope: ChatScope,
        text: String,
        reply: oneshot::Sender<Result<SendReceipt, ChatError>>,
    },
    PublishAttachment {
        channel: String,
        attachment_id: String,
        caption: String,
        reply: oneshot::Sender<Result<SendReceipt, ChatError>>,
    },
    Limits {
        reply: oneshot::Sender<Result<AttachmentLimits, ChatError>>,
    },
    Upload {
        upload: AttachmentUpload,
        reply: oneshot::Sender<Result<UploadHandle, ChatError>>,
    },
    Download {
        channel: String,
        id: String,
        target: DownloadTarget,
        reply: oneshot::Sender<Result<DownloadHandle, ChatError>>,
    },
    Thumbnail {
        channel: String,
        id: String,
        reply: oneshot::Sender<Result<AttachmentBytes, ChatError>>,
    },
    Preview {
        channel: String,
        id: String,
        reply: oneshot::Sender<Result<AttachmentBytes, ChatError>>,
    },
}

impl ChatRuntime {
    pub(crate) fn new(
        state: Arc<Mutex<Status>>,
        cancel: CancellationToken,
        directory: PathBuf,
        origin: String,
        insecure: bool,
        ws_tx: mpsc::UnboundedSender<ChatWsCommand>,
    ) -> Self {
        Self {
            state,
            cancel,
            directory,
            origin,
            insecure,
            session: Arc::new(Mutex::new(SessionSlot::default())),
            active: AtomicBool::new(false),
            ready_generation: std::sync::atomic::AtomicU64::new(0),
            notice_tx: Mutex::new(None),
            command_tx: Mutex::new(None),
            snapshot: Arc::new(Mutex::new(ChatSnapshot::default())),
            started: Mutex::new(None),
            ws_tx,
            transfers: Arc::new(TransferRegistry::default()),
        }
    }

    pub(crate) fn start(self: &Arc<Self>, options: ChatOptions) -> ChatHandle {
        let mut started = self.started.lock().unwrap_or_else(|e| e.into_inner());
        if started.is_none() {
            let options = options.validated();
            let (notice_tx, notice_rx) = mpsc::unbounded_channel();
            let (command_tx, command_rx) = mpsc::unbounded_channel();
            *self.notice_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(notice_tx);
            *self.command_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(command_tx);
            self.active.store(true, Ordering::Release);
            let runtime = self.clone();
            match thread::Builder::new()
                .name("ycall-chat".into())
                .spawn(move || {
                    let result = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build();
                    match result {
                        Ok(rt) => {
                            let handle = rt.handle().clone();
                            rt.block_on(chat_thread(
                                runtime, options, handle, notice_rx, command_rx,
                            ));
                        }
                        Err(_) => {
                            runtime.active.store(false, Ordering::Release);
                        }
                    }
                }) {
                Ok(join) => *started = Some(join),
                Err(_) => {
                    self.active.store(false, Ordering::Release);
                }
            }
        }
        ChatHandle {
            runtime: self.clone(),
        }
    }

    pub(crate) fn notify(&self, notice: ChatNotice) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        if let Some(sender) = self
            .notice_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            let _ = sender.send(notice);
        }
    }

    pub(crate) fn set_connected(&self, generation: u64, token: Option<String>, server_id: String) {
        self.ready_generation.store(0, Ordering::Release);
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_connected(generation, token, server_id);
    }

    /// Only called once the session is in its final channel (after any resume
    /// Join), so reconnect catch-up sees the right channel on the first notice.
    pub(crate) fn mark_ready(&self, generation: u64) {
        self.ready_generation.store(generation, Ordering::Release);
    }

    pub(crate) fn clear_session(&self) {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear_token();
        self.ready_generation.store(0, Ordering::Release);
    }

    fn snapshot(&self) -> ChatSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[derive(Clone)]
pub struct ChatHandle {
    runtime: Arc<ChatRuntime>,
}

impl ChatHandle {
    pub fn snapshot(&self) -> ChatSnapshot {
        self.runtime.snapshot()
    }

    pub fn snapshot_since(&self, revision: u64) -> Option<ChatSnapshot> {
        let snapshot = self.runtime.snapshot();
        (snapshot.revision != revision).then_some(snapshot)
    }

    async fn request<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T, ChatError>>) -> ChatCommand,
    ) -> Result<T, ChatError> {
        let (reply, receiver) = oneshot::channel();
        let sender = self
            .runtime
            .command_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or(ChatError::NotConnected)?;
        sender
            .send(build(reply))
            .map_err(|_| ChatError::NotConnected)?;
        receiver
            .await
            .map_err(|_| ChatError::ConnectionLost("聊天子系统已停止".into()))?
    }

    pub async fn wait_loaded(&self, scope: ChatScope) -> Result<(), ChatError> {
        self.request(|reply| ChatCommand::WaitLoaded { scope, reply })
            .await
    }

    pub async fn load_older(&self, scope: ChatScope) -> Result<HistoryPage, ChatError> {
        self.request(|reply| ChatCommand::LoadOlder { scope, reply })
            .await
    }

    pub async fn refresh(&self, scope: ChatScope) -> Result<HistoryPage, ChatError> {
        self.request(|reply| ChatCommand::Refresh { scope, reply })
            .await
    }

    pub async fn send_channel_text(&self, text: &str) -> Result<SendReceipt, ChatError> {
        let text = text.to_owned();
        self.request(|reply| ChatCommand::SendText {
            scope: ChatScope::Channel,
            text,
            reply,
        })
        .await
    }

    pub async fn send_server_text(&self, text: &str) -> Result<SendReceipt, ChatError> {
        let text = text.to_owned();
        self.request(|reply| ChatCommand::SendText {
            scope: ChatScope::Server,
            text,
            reply,
        })
        .await
    }

    pub async fn attachment_limits(&self) -> Result<AttachmentLimits, ChatError> {
        self.request(|reply| ChatCommand::Limits { reply }).await
    }

    pub async fn upload_attachment(
        &self,
        upload: AttachmentUpload,
    ) -> Result<UploadHandle, ChatError> {
        self.request(|reply| ChatCommand::Upload { upload, reply })
            .await
    }

    pub async fn publish_attachment(
        &self,
        channel: &str,
        attachment_id: &str,
        caption: &str,
    ) -> Result<SendReceipt, ChatError> {
        let channel = channel.to_owned();
        let attachment_id = attachment_id.to_owned();
        let caption = caption.to_owned();
        self.request(|reply| ChatCommand::PublishAttachment {
            channel,
            attachment_id,
            caption,
            reply,
        })
        .await
    }

    pub async fn download_attachment(
        &self,
        channel: &str,
        id: &str,
        target: DownloadTarget,
    ) -> Result<DownloadHandle, ChatError> {
        let channel = channel.to_owned();
        let id = id.to_owned();
        self.request(|reply| ChatCommand::Download {
            channel,
            id,
            target,
            reply,
        })
        .await
    }

    pub async fn fetch_thumbnail(
        &self,
        channel: &str,
        id: &str,
    ) -> Result<AttachmentBytes, ChatError> {
        let channel = channel.to_owned();
        let id = id.to_owned();
        self.request(|reply| ChatCommand::Thumbnail { channel, id, reply })
            .await
    }

    pub async fn fetch_preview(
        &self,
        channel: &str,
        id: &str,
    ) -> Result<AttachmentBytes, ChatError> {
        let channel = channel.to_owned();
        let id = id.to_owned();
        self.request(|reply| ChatCommand::Preview { channel, id, reply })
            .await
    }

    pub async fn fetch_image(
        &self,
        channel: &str,
        attachment: &AttachmentInfo,
    ) -> Result<AttachmentBytes, ChatError> {
        if attachment.thumbnail.is_some() {
            match self.fetch_thumbnail(channel, &attachment.id).await {
                Ok(bytes) => return Ok(bytes),
                Err(ChatError::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
        }
        match attachment.kind {
            Some(AttachmentKind::Image) | None => self.fetch_preview(channel, &attachment.id).await,
            Some(AttachmentKind::Video | AttachmentKind::File) => {
                Err(ChatError::UnsupportedPreview)
            }
        }
    }
}

/// One-shot outcome shared by transfer handles. `wait` is runtime-agnostic and
/// also resolves if the owning connection is shut down.
struct Outcome<T> {
    result: Mutex<Option<Result<T, ChatError>>>,
    notify: Notify,
}

impl<T: Clone> Outcome<T> {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            notify: Notify::new(),
        }
    }

    fn set(&self, value: Result<T, ChatError>) {
        let mut result = self.result.lock().unwrap_or_else(|e| e.into_inner());
        if result.is_none() {
            *result = Some(value);
        }
        drop(result);
        self.notify.notify_waiters();
    }

    async fn wait(&self, shutdown: &CancellationToken) -> Result<T, ChatError> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Register before checking so a concurrent `set` cannot be missed.
            notified.as_mut().enable();
            if let Some(value) = self
                .result
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                return value;
            }
            if shutdown.is_cancelled() {
                return Err(ChatError::ConnectionLost("连接已关闭".into()));
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = shutdown.cancelled() => {
                    if let Some(value) = self.result.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                        return value;
                    }
                    return Err(ChatError::ConnectionLost("连接已关闭".into()));
                }
            }
        }
    }
}

pub struct UploadHandle {
    progress: Arc<TransferState>,
    cancel: CancellationToken,
    outcome: Arc<Outcome<UploadedAttachment>>,
    shutdown: CancellationToken,
}

impl UploadHandle {
    pub fn progress(&self) -> UploadProgress {
        self.progress.progress()
    }

    pub fn cancel(&self) {
        self.progress.set_cancel_reason(CancelReason::User);
        self.cancel.cancel();
    }

    pub async fn finish(&self) -> Result<UploadedAttachment, ChatError> {
        self.outcome.wait(&self.shutdown).await
    }
}

pub struct DownloadHandle {
    progress: Arc<TransferState>,
    cancel: CancellationToken,
    outcome: Arc<Outcome<DownloadedFile>>,
    shutdown: CancellationToken,
}

impl DownloadHandle {
    pub fn progress(&self) -> UploadProgress {
        self.progress.progress()
    }

    pub fn cancel(&self) {
        self.progress.set_cancel_reason(CancelReason::User);
        self.cancel.cancel();
    }

    pub async fn finish(&self) -> Result<DownloadedFile, ChatError> {
        self.outcome.wait(&self.shutdown).await
    }
}

#[derive(Clone)]
struct View {
    connected: bool,
    phase: String,
    generation: u64,
    uid: String,
    channel: Option<String>,
    chat_history: bool,
    capabilities: ChatCapabilities,
}

fn read_view(runtime: &ChatRuntime) -> View {
    let status = runtime
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let channel = status
        .snapshot
        .as_ref()
        .and_then(|snapshot| {
            snapshot
                .members
                .iter()
                .find(|member| member.uid == status.uid)
                .map(|member| member.channel.clone())
        })
        .filter(|channel| !channel.is_empty());
    let mut capabilities = ChatCapabilities::default();
    if let Some(snapshot) = status.snapshot.as_ref() {
        capabilities.history = status.chat_history;
        if let Some(channel) = channel.as_deref() {
            capabilities.channel_text = snapshot.access.can_channel(channel, "text");
            capabilities.attach_files =
                status.chat_history && snapshot.access.can_channel(channel, "attach_files");
            capabilities.read_messages = snapshot.access.can_channel(channel, "read_messages");
        }
        capabilities.server_text = snapshot.access.can_server("server_text");
    }
    View {
        connected: status.phase == "connected"
            && status.snapshot.is_some()
            && runtime.ready_generation.load(Ordering::Acquire) == status.generation,
        phase: status.phase,
        generation: status.generation,
        uid: status.uid,
        channel,
        chat_history: status.chat_history,
        capabilities,
    }
}

enum PendingWs {
    SendText {
        scope: ChatScope,
        channel: Option<String>,
        text: String,
        observed: Option<(i64, i64)>,
        reply: Option<oneshot::Sender<Result<SendReceipt, ChatError>>>,
        deadline: Instant,
    },
    PublishAttachment {
        channel: String,
        attachment_id: String,
        observed: Option<(i64, i64)>,
        reply: Option<oneshot::Sender<Result<SendReceipt, ChatError>>>,
        deadline: Instant,
    },
    History {
        scope: ChatScope,
        deadline: Instant,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryMode {
    Initial,
    Refresh,
    Older,
    CatchUp,
}

struct HistoryOp {
    mode: HistoryMode,
    request_id: String,
    channel: Option<String>,
    reply: Option<oneshot::Sender<Result<HistoryPage, ChatError>>>,
}

struct Actor {
    runtime: Arc<ChatRuntime>,
    options: ChatOptions,
    handle: tokio::runtime::Handle,
    timeline: Timeline,
    server: Timeline,
    capabilities: ChatCapabilities,
    active_channel: Option<String>,
    generation: u64,
    chat_history: bool,
    own_uid: String,
    http: Option<Result<PinnedHttp, ChatError>>,
    pending_ws: HashMap<String, PendingWs>,
    channel_op: Option<HistoryOp>,
    server_op: Option<HistoryOp>,
    channel_waiters: Vec<oneshot::Sender<Result<(), ChatError>>>,
    server_waiters: Vec<oneshot::Sender<Result<(), ChatError>>>,
    request_counter: u64,
    nonce: u64,
    revision: u64,
}

async fn chat_thread(
    runtime: Arc<ChatRuntime>,
    options: ChatOptions,
    handle: tokio::runtime::Handle,
    mut notices: mpsc::UnboundedReceiver<ChatNotice>,
    mut commands: mpsc::UnboundedReceiver<ChatCommand>,
) {
    let mut actor = Actor {
        runtime: runtime.clone(),
        options,
        handle,
        timeline: Timeline::default(),
        server: Timeline::default(),
        capabilities: ChatCapabilities::default(),
        active_channel: None,
        generation: 0,
        chat_history: false,
        own_uid: String::new(),
        http: None,
        pending_ws: HashMap::new(),
        channel_op: None,
        server_op: None,
        channel_waiters: Vec::new(),
        server_waiters: Vec::new(),
        request_counter: 0,
        nonce: rand::random::<u64>(),
        revision: 0,
    };
    actor.sync_from_status();
    actor.publish();
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = runtime.cancel.cancelled() => break,
            notice = notices.recv() => {
                let Some(notice) = notice else { break };
                match notice {
                    ChatNotice::Connected | ChatNotice::Snapshot => actor.sync_from_status(),
                    ChatNotice::Event(event) => actor.on_live_event(event),
                    ChatNotice::WsResponse(event) => actor.on_ws_response(event),
                    ChatNotice::Disconnected => actor.on_disconnected(),
                }
                actor.publish();
            }
            command = commands.recv() => {
                let Some(command) = command else { break };
                actor.on_command(command);
                actor.publish();
            }
            _ = ticker.tick() => {
                actor.on_tick();
                actor.publish();
            }
        }
    }
    actor.shutdown();
}

impl Actor {
    fn next_request(&mut self) -> String {
        self.request_counter = self.request_counter.wrapping_add(1);
        format!("chat-{:x}-{}", self.nonce, self.request_counter)
    }

    fn publish(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        let degraded_reason = if self.chat_history {
            None
        } else {
            Some(
                "此服务器不支持聊天记录（chat_history=false），仅实时消息可用；附件功能已禁用"
                    .into(),
            )
        };
        let snapshot = ChatSnapshot {
            revision: self.revision,
            generation: self.generation,
            chat_history: self.chat_history,
            active_channel: self.active_channel.clone(),
            capabilities: self.capabilities,
            channel: self.timeline.snapshot(),
            server: self.server.snapshot(),
            degraded_reason,
        };
        *self
            .runtime
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = snapshot;
    }

    fn sync_from_status(&mut self) {
        let view = read_view(&self.runtime);
        if view.connected {
            self.apply_view(view);
        } else {
            self.capabilities = view.capabilities;
            self.chat_history = view.chat_history;
            self.own_uid = view.uid;
        }
    }

    fn rebuild_http(&mut self, view: &View) {
        if !view.chat_history {
            self.http = None;
            return;
        }
        let (_, server_id, token) = self
            .runtime
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot();
        let token = match token {
            Some(token) if valid_session_token(&token) => token,
            _ => {
                self.http = Some(Err(ChatError::SessionUnavailable));
                return;
            }
        };
        let http = PinnedHttp::new(
            &self.runtime.directory,
            &self.runtime.origin,
            self.runtime.insecure,
            &server_id,
            token,
        );
        self.http = Some(http);
    }

    fn http(&self) -> Result<PinnedHttp, ChatError> {
        match &self.http {
            Some(Ok(http)) => Ok(http.clone()),
            Some(Err(error)) => Err(error.clone()),
            None => Err(ChatError::NotConnected),
        }
    }

    fn apply_view(&mut self, view: View) {
        let old_generation = self.generation;
        let old_channel = self.active_channel.clone();
        let generation_changed = view.generation != self.generation;
        let history_changed = view.chat_history != self.chat_history;
        self.capabilities = view.capabilities;
        self.chat_history = view.chat_history;
        self.own_uid = view.uid.clone();

        if !view.connected {
            return;
        }

        if generation_changed || history_changed {
            if old_generation != 0 && generation_changed {
                // Capture anchors only for timelines that were loaded before
                // the new generation; events received after reconnect are
                // merged but never become anchors.
                let channel_changed = old_channel != view.channel;
                if channel_changed {
                    if self.chat_history {
                        self.server.capture_pending_anchors();
                    }
                } else {
                    self.timeline.capture_pending_anchors();
                    self.server.capture_pending_anchors();
                }
            }
            self.generation = view.generation;
            self.rebuild_http(&view);
            self.runtime
                .transfers
                .cancel_older_generations(self.generation, CancelReason::Session);
            if old_generation != 0 && old_channel != view.channel {
                // Pending channel work was already failed on disconnect; drop
                // the old channel timeline before loading the new one.
                self.timeline.reset();
                self.resolve_channel_waiters_error(ChatError::ChannelChanged);
            }
            self.active_channel = view.channel.clone();
            self.reconcile_history(true);
        } else {
            if old_channel != view.channel {
                self.cancel_channel_work(ChatError::ChannelChanged, old_channel.as_deref());
                self.timeline.reset();
                self.resolve_channel_waiters_error(ChatError::ChannelChanged);
            }
            self.active_channel = view.channel.clone();
            if !self.chat_history {
                self.reconcile_history(false);
                return;
            }
            self.reconcile_channel(false);
            self.reconcile_server(false);
        }
    }

    fn capture_anchors_for_current_generation(&mut self) {
        if !self.chat_history {
            return;
        }
        self.timeline.capture_pending_anchors();
        self.server.capture_pending_anchors();
    }

    fn reconcile_history(&mut self, reconnect: bool) {
        if !self.chat_history {
            self.fail_history_ops(ChatError::UnsupportedHistory);
            self.timeline.status = TimelineStatus::Unsupported;
            self.server.status = TimelineStatus::Unsupported;
            self.timeline.catch_up = None;
            self.server.catch_up = None;
            self.timeline.pending_anchors = None;
            self.server.pending_anchors = None;
            self.resolve_waiters_error(ChatError::UnsupportedHistory);
            return;
        }
        self.reconcile_channel(reconnect);
        self.reconcile_server(reconnect);
    }

    fn reconcile_channel(&mut self, reconnect: bool) {
        let channel = self.active_channel.clone();
        let readable = self.capabilities.read_messages;
        if channel.is_none() {
            if self.timeline.status != TimelineStatus::Idle {
                self.fail_channel_history(ChatError::ChannelChanged);
                self.timeline.reset();
                self.resolve_channel_waiters_error(ChatError::ChannelChanged);
            }
            self.timeline.status = TimelineStatus::Idle;
            return;
        }
        if !readable {
            if self.timeline.status != TimelineStatus::PermissionDenied {
                let error = ChatError::Permission("没有读取此频道消息的权限".into());
                self.cancel_channel_work(error.clone(), channel.as_deref());
                self.timeline.clear_for_permission_loss();
                self.resolve_channel_waiters_error(error);
            }
            return;
        }
        if self.channel_op.is_some() {
            return;
        }
        let anchor_state = self.timeline.pending_anchors.clone();
        if reconnect {
            if self.timeline.has_loaded
                && anchor_state
                    .as_ref()
                    .is_some_and(|anchors| !anchors.is_empty())
            {
                self.start_catch_up(ChatScope::Channel, None);
            } else if !self.timeline.has_loaded
                || self.timeline.status == TimelineStatus::Error
                || anchor_state
                    .as_ref()
                    .is_some_and(|anchors| anchors.is_empty())
                || matches!(
                    self.timeline.status,
                    TimelineStatus::Unsupported | TimelineStatus::PermissionDenied
                )
            {
                self.start_latest(ChatScope::Channel, HistoryMode::Initial, None);
            }
        } else if !self.timeline.has_loaded
            && matches!(
                self.timeline.status,
                TimelineStatus::Idle
                    | TimelineStatus::Unsupported
                    | TimelineStatus::PermissionDenied
            )
        {
            self.start_latest(ChatScope::Channel, HistoryMode::Initial, None);
        }
    }

    fn reconcile_server(&mut self, reconnect: bool) {
        if self.server_op.is_some() {
            return;
        }
        let anchor_state = self.server.pending_anchors.clone();
        if reconnect {
            if self.server.has_loaded
                && anchor_state
                    .as_ref()
                    .is_some_and(|anchors| !anchors.is_empty())
            {
                self.start_catch_up(ChatScope::Server, None);
            } else if !self.server.has_loaded
                || self.server.status == TimelineStatus::Error
                || anchor_state
                    .as_ref()
                    .is_some_and(|anchors| anchors.is_empty())
                || matches!(
                    self.server.status,
                    TimelineStatus::Unsupported | TimelineStatus::PermissionDenied
                )
            {
                self.start_latest(ChatScope::Server, HistoryMode::Initial, None);
            }
        } else if !self.server.has_loaded
            && matches!(
                self.server.status,
                TimelineStatus::Idle
                    | TimelineStatus::Unsupported
                    | TimelineStatus::PermissionDenied
            )
        {
            self.start_latest(ChatScope::Server, HistoryMode::Initial, None);
        }
    }

    fn fail_history_ops(&mut self, error: ChatError) {
        for scope in [ChatScope::Channel, ChatScope::Server] {
            if let Some(op) = self.take_op(scope) {
                self.pending_ws.remove(&op.request_id);
                if let Some(reply) = op.reply {
                    let _ = reply.send(Err(error.clone()));
                }
            }
        }
    }

    fn cancel_channel_work(&mut self, error: ChatError, target: Option<&str>) {
        self.fail_channel_history(error.clone());
        self.runtime
            .transfers
            .cancel_channel(target.unwrap_or(""), CancelReason::Channel);
        let Some(target) = target else {
            return;
        };
        self.pending_ws.retain(|_, pending| match pending {
            PendingWs::SendText {
                scope,
                channel,
                reply,
                ..
            } => {
                if *scope == ChatScope::Channel && channel.as_deref() == Some(target) {
                    if let Some(reply) = reply.take() {
                        let _ = reply.send(Err(ChatError::ResultUnknown(
                            "频道状态已改变，发送结果未确认，请核对历史".into(),
                        )));
                    }
                    false
                } else {
                    true
                }
            }
            PendingWs::PublishAttachment { channel, reply, .. } => {
                if channel == target {
                    if let Some(reply) = reply.take() {
                        let _ = reply.send(Err(ChatError::ResultUnknown(
                            "频道状态已改变，发送结果未确认，请核对历史".into(),
                        )));
                    }
                    false
                } else {
                    true
                }
            }
            PendingWs::History { .. } => true,
        });
    }

    fn fail_channel_history(&mut self, error: ChatError) {
        if let Some(op) = self.channel_op.take() {
            self.pending_ws.remove(&op.request_id);
            if let Some(reply) = op.reply {
                let _ = reply.send(Err(error));
            }
        }
    }

    fn take_op(&mut self, scope: ChatScope) -> Option<HistoryOp> {
        match scope {
            ChatScope::Channel => self.channel_op.take(),
            ChatScope::Server => self.server_op.take(),
        }
    }

    fn op(&self, scope: ChatScope) -> Option<&HistoryOp> {
        match scope {
            ChatScope::Channel => self.channel_op.as_ref(),
            ChatScope::Server => self.server_op.as_ref(),
        }
    }

    fn op_request_id(&self, scope: ChatScope) -> Option<String> {
        self.op(scope).map(|op| op.request_id.clone())
    }

    fn timeline(&self, scope: ChatScope) -> &Timeline {
        match scope {
            ChatScope::Channel => &self.timeline,
            ChatScope::Server => &self.server,
        }
    }

    fn timeline_mut(&mut self, scope: ChatScope) -> &mut Timeline {
        match scope {
            ChatScope::Channel => &mut self.timeline,
            ChatScope::Server => &mut self.server,
        }
    }

    fn waiters_mut(
        &mut self,
        scope: ChatScope,
    ) -> &mut Vec<oneshot::Sender<Result<(), ChatError>>> {
        match scope {
            ChatScope::Channel => &mut self.channel_waiters,
            ChatScope::Server => &mut self.server_waiters,
        }
    }

    fn resolve_waiters(&mut self, scope: ChatScope) {
        let outcome = match self.timeline(scope).status {
            TimelineStatus::Ready => Ok(()),
            TimelineStatus::Unsupported => Err(ChatError::UnsupportedHistory),
            TimelineStatus::PermissionDenied => {
                Err(ChatError::Permission("没有读取此频道消息的权限".into()))
            }
            TimelineStatus::Error => Err(self
                .timeline(scope)
                .last_error
                .clone()
                .unwrap_or_else(|| ChatError::Protocol("历史加载失败".into()))),
            _ => return,
        };
        // Publish before waking waiters so `wait_loaded().await` followed by
        // `snapshot()` always observes the state that satisfied the wait.
        self.publish();
        let waiters = std::mem::take(self.waiters_mut(scope));
        for waiter in waiters {
            let _ = waiter.send(outcome.clone());
        }
    }

    fn resolve_channel_waiters_error(&mut self, error: ChatError) {
        self.publish();
        let waiters = std::mem::take(&mut self.channel_waiters);
        for waiter in waiters {
            let _ = waiter.send(Err(error.clone()));
        }
    }

    fn resolve_waiters_error(&mut self, error: ChatError) {
        self.publish();
        for scope in [ChatScope::Channel, ChatScope::Server] {
            let waiters = std::mem::take(self.waiters_mut(scope));
            for waiter in waiters {
                let _ = waiter.send(Err(error.clone()));
            }
        }
    }

    fn send_ws(&self, id: &str, command: Value) -> Result<(), ChatError> {
        self.runtime
            .ws_tx
            .send(ChatWsCommand {
                id: id.to_owned(),
                generation: self.generation,
                command,
            })
            .map_err(|_| ChatError::NotConnected)
    }

    fn start_latest(
        &mut self,
        scope: ChatScope,
        mode: HistoryMode,
        reply: Option<oneshot::Sender<Result<HistoryPage, ChatError>>>,
    ) {
        if self.op(scope).is_some() {
            if let Some(reply) = reply {
                let _ = reply.send(Err(ChatError::Busy("正在加载历史，请稍后重试".into())));
            }
            return;
        }
        let channel = match scope {
            ChatScope::Channel => self.active_channel.clone(),
            ChatScope::Server => None,
        };
        let request_id = self.next_request();
        let mut command = json!({
            "type": "history",
            "scope": scope_name(scope),
            "limit": self.options.page_limit,
        });
        let op = HistoryOp {
            mode,
            request_id: request_id.clone(),
            channel: channel.clone(),
            reply,
        };
        self.set_op(scope, op);
        self.timeline_mut(scope)
            .set_status(TimelineStatus::LoadingLatest);
        self.timeline_mut(scope).set_error(None);
        command["request"] = json!(request_id);
        let pending = PendingWs::History {
            scope,
            deadline: Instant::now() + WS_REQUEST_TIMEOUT,
        };
        self.pending_ws.insert(request_id.clone(), pending);
        if let Err(error) = self.send_ws(&request_id, command) {
            self.pending_ws.remove(&request_id);
            self.fail_op_error(scope, error);
        }
    }

    fn start_older(
        &mut self,
        scope: ChatScope,
        cursor: HistoryCursor,
        reply: oneshot::Sender<Result<HistoryPage, ChatError>>,
    ) {
        let channel = match scope {
            ChatScope::Channel => self.active_channel.clone(),
            ChatScope::Server => None,
        };
        let request_id = self.next_request();
        let command = json!({
            "type": "history",
            "request": request_id,
            "scope": scope_name(scope),
            "before": cursor.as_str(),
            "limit": self.options.page_limit,
        });
        self.set_op(
            scope,
            HistoryOp {
                mode: HistoryMode::Older,
                request_id: request_id.clone(),
                channel,
                reply: Some(reply),
            },
        );
        self.timeline_mut(scope)
            .set_status(TimelineStatus::LoadingOlder);
        self.pending_ws.insert(
            request_id.clone(),
            PendingWs::History {
                scope,
                deadline: Instant::now() + WS_REQUEST_TIMEOUT,
            },
        );
        if let Err(error) = self.send_ws(&request_id, command) {
            self.pending_ws.remove(&request_id);
            self.fail_op_error(scope, error);
        }
    }

    fn start_catch_up(
        &mut self,
        scope: ChatScope,
        reply: Option<oneshot::Sender<Result<HistoryPage, ChatError>>>,
    ) {
        let anchors = self.timeline(scope).pending_anchors.clone();
        let Some(anchors) = anchors else {
            if let Some(reply) = reply {
                let _ = reply.send(Err(ChatError::Protocol("缺少重连补齐锚点".into())));
            }
            return;
        };
        if anchors.is_empty() {
            self.start_latest(scope, HistoryMode::Initial, reply);
            return;
        }
        self.timeline_mut(scope).start_catch_up(anchors);
        let channel = match scope {
            ChatScope::Channel => self.active_channel.clone(),
            ChatScope::Server => None,
        };
        let request_id = self.next_request();
        let command = json!({
            "type": "history",
            "request": request_id,
            "scope": scope_name(scope),
            "limit": 100,
        });
        self.set_op(
            scope,
            HistoryOp {
                mode: HistoryMode::CatchUp,
                request_id: request_id.clone(),
                channel,
                reply,
            },
        );
        self.pending_ws.insert(
            request_id.clone(),
            PendingWs::History {
                scope,
                deadline: Instant::now() + WS_REQUEST_TIMEOUT,
            },
        );
        if let Err(error) = self.send_ws(&request_id, command) {
            self.pending_ws.remove(&request_id);
            self.fail_op_error(scope, error);
        }
    }

    fn continue_catch_up(&mut self, scope: ChatScope, cursor: HistoryCursor) {
        let Some(old_id) = self.op(scope).map(|op| op.request_id.clone()) else {
            return;
        };
        let request_id = self.next_request();
        let command = json!({
            "type": "history",
            "request": request_id,
            "scope": scope_name(scope),
            "before": cursor.as_str(),
            "limit": 100,
        });
        if let Some(op) = self.op_mut(scope) {
            op.request_id = request_id.clone();
        }
        self.pending_ws.remove(&old_id);
        self.pending_ws.insert(
            request_id.clone(),
            PendingWs::History {
                scope,
                deadline: Instant::now() + WS_REQUEST_TIMEOUT,
            },
        );
        if let Err(error) = self.send_ws(&request_id, command) {
            self.pending_ws.remove(&request_id);
            self.fail_op_error(scope, error);
        }
    }

    fn set_op(&mut self, scope: ChatScope, op: HistoryOp) {
        match scope {
            ChatScope::Channel => self.channel_op = Some(op),
            ChatScope::Server => self.server_op = Some(op),
        }
    }

    fn op_mut(&mut self, scope: ChatScope) -> Option<&mut HistoryOp> {
        match scope {
            ChatScope::Channel => self.channel_op.as_mut(),
            ChatScope::Server => self.server_op.as_mut(),
        }
    }

    fn fail_op_error(&mut self, scope: ChatScope, error: ChatError) {
        let op = self.take_op(scope);
        let mode = op.as_ref().map(|op| op.mode);
        let reply = op.and_then(|op| op.reply);
        match mode {
            Some(HistoryMode::CatchUp) => {
                self.timeline_mut(scope).abort_catch_up(error.clone());
            }
            Some(HistoryMode::Older) => {
                self.timeline_mut(scope).set_status(TimelineStatus::Ready);
                self.timeline_mut(scope).set_error(Some(error.clone()));
            }
            Some(HistoryMode::Initial) => {
                if self.timeline(scope).has_loaded {
                    self.timeline_mut(scope).set_status(TimelineStatus::Ready);
                } else {
                    self.timeline_mut(scope).set_status(TimelineStatus::Error);
                }
                self.timeline_mut(scope).set_error(Some(error.clone()));
            }
            Some(HistoryMode::Refresh) => {
                let has_loaded = self.timeline(scope).has_loaded;
                self.timeline_mut(scope).set_status(if has_loaded {
                    TimelineStatus::Ready
                } else {
                    TimelineStatus::Error
                });
                self.timeline_mut(scope).set_error(Some(error.clone()));
            }
            None => {}
        }
        self.publish();
        if let Some(reply) = reply {
            let _ = reply.send(Err(error));
        }
        self.resolve_waiters(scope);
    }

    fn page_has_older(&self, scope: ChatScope) -> bool {
        self.timeline(scope).older_cursor.is_some()
    }

    fn fail_all_ws(&mut self, error: ChatError) {
        for (_, pending) in self.pending_ws.drain() {
            match pending {
                PendingWs::SendText { reply, .. } | PendingWs::PublishAttachment { reply, .. } => {
                    if let Some(reply) = reply {
                        let _ = reply.send(Err(error.clone()));
                    }
                }
                PendingWs::History { .. } => {}
            }
        }
    }

    fn on_tick(&mut self) {
        let now = Instant::now();
        let expired: Vec<String> = self
            .pending_ws
            .iter()
            .filter_map(|(id, pending)| {
                let deadline = match pending {
                    PendingWs::SendText { deadline, .. }
                    | PendingWs::PublishAttachment { deadline, .. }
                    | PendingWs::History { deadline, .. } => *deadline,
                };
                (deadline <= now).then(|| id.clone())
            })
            .collect();
        for id in expired {
            let Some(pending) = self.pending_ws.remove(&id) else {
                continue;
            };
            match pending {
                PendingWs::SendText { reply, .. } | PendingWs::PublishAttachment { reply, .. } => {
                    if let Some(reply) = reply {
                        let _ = reply.send(Err(ChatError::ResultUnknown(
                            "发送结果未确认，请查看最新历史".into(),
                        )));
                    }
                }
                PendingWs::History { scope, .. } => {
                    if self.op_request_id(scope).as_deref() == Some(id.as_str()) {
                        self.fail_op_error(scope, ChatError::Timeout);
                    }
                }
            }
        }
    }

    fn on_disconnected(&mut self) {
        self.capture_anchors_for_current_generation();
        self.http = None;
        self.runtime.transfers.cancel_all(CancelReason::Session);
        let mut replies = Vec::new();
        for scope in [ChatScope::Channel, ChatScope::Server] {
            if let Some(op) = self.op(scope) {
                let mode = op.mode;
                let request_id = op.request_id.clone();
                self.pending_ws.remove(&request_id);
                let reply = self.take_op(scope).and_then(|op| op.reply);
                if let Some(reply) = reply {
                    replies.push(reply);
                }
                let timeline = self.timeline_mut(scope);
                match mode {
                    HistoryMode::CatchUp => {
                        timeline.abort_catch_up(ChatError::ConnectionLost(
                            "连接已断开，重连后将自动补齐".into(),
                        ));
                    }
                    HistoryMode::Older => {
                        if timeline.has_loaded {
                            timeline.set_status(TimelineStatus::Ready);
                        }
                        timeline.set_error(Some(ChatError::ConnectionLost("连接已断开".into())));
                    }
                    HistoryMode::Initial | HistoryMode::Refresh => {
                        timeline.set_status(if timeline.has_loaded {
                            TimelineStatus::Ready
                        } else {
                            TimelineStatus::Idle
                        });
                    }
                }
            }
        }
        self.publish();
        self.fail_all_ws(ChatError::result_unknown());
        for reply in replies {
            let _ = reply.send(Err(ChatError::ConnectionLost(
                "连接已断开，重连后将自动补齐历史".into(),
            )));
        }
        for scope in [ChatScope::Channel, ChatScope::Server] {
            let waiters = std::mem::take(self.waiters_mut(scope));
            for waiter in waiters {
                let _ = waiter.send(Err(ChatError::ConnectionLost(
                    "连接已断开，重连后将自动补齐历史".into(),
                )));
            }
        }
    }

    fn shutdown(&mut self) {
        self.runtime.transfers.cancel_all(CancelReason::Shutdown);
        let error = ChatError::ConnectionLost("连接已关闭".into());
        self.fail_all_ws(error.clone());
        self.fail_history_ops(error.clone());
        self.resolve_waiters_error(error);
    }

    fn on_live_event(&mut self, event: Value) {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        let seq = event.get("seq").and_then(Value::as_i64);
        let created_at = event.get("created_at").and_then(Value::as_i64);
        let uid = event
            .get("uid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let nickname = event
            .get("nickname")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        match kind {
            "text" => {
                let Some(channel) = event.get("channel").and_then(Value::as_str) else {
                    return;
                };
                if self.active_channel.as_deref() != Some(channel) {
                    return;
                }
                let text = event
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let msg = NewMessage {
                    seq,
                    created_at,
                    uid: uid.clone(),
                    nickname,
                    text: text.clone(),
                    channel: Some(channel.to_owned()),
                    attachment: None,
                };
                let _ = self.timeline.insert_live(msg);
                if uid == self.own_uid {
                    self.match_pending_send(
                        ChatScope::Channel,
                        Some(channel),
                        &text,
                        seq,
                        created_at,
                    );
                }
            }
            "server_text" => {
                let text = event
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let msg = NewMessage {
                    seq,
                    created_at,
                    uid: uid.clone(),
                    nickname,
                    text: text.clone(),
                    channel: None,
                    attachment: None,
                };
                let _ = self.server.insert_live(msg);
                if uid == self.own_uid {
                    self.match_pending_send(ChatScope::Server, None, &text, seq, created_at);
                }
            }
            "attachment" => {
                let Some(channel) = event.get("channel").and_then(Value::as_str) else {
                    return;
                };
                if self.active_channel.as_deref() != Some(channel) {
                    return;
                }
                let Some(file) = event.get("file") else {
                    return;
                };
                let Ok(attachment) = parse_attachment_info(file) else {
                    return;
                };
                let attachment_id = attachment.id.clone();
                let text = event
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let msg = NewMessage {
                    seq,
                    created_at,
                    uid: uid.clone(),
                    nickname,
                    text,
                    channel: Some(channel.to_owned()),
                    attachment: Some(attachment),
                };
                let _ = self.timeline.insert_live(msg);
                if uid == self.own_uid {
                    self.match_pending_publish(channel, &attachment_id, seq, created_at);
                }
            }
            _ => {}
        }
    }

    fn match_pending_send(
        &mut self,
        scope: ChatScope,
        channel: Option<&str>,
        text: &str,
        seq: Option<i64>,
        created_at: Option<i64>,
    ) {
        let Some(seq) = seq else { return };
        let Some(created_at) = created_at else { return };
        for pending in self.pending_ws.values_mut() {
            if let PendingWs::SendText {
                scope: pending_scope,
                channel: pending_channel,
                text: pending_text,
                observed,
                ..
            } = pending
                && *pending_scope == scope
                && pending_channel.as_deref() == channel
                && pending_text == text
                && observed.is_none()
            {
                *observed = Some((seq, created_at));
                break;
            }
        }
    }

    fn match_pending_publish(
        &mut self,
        channel: &str,
        attachment_id: &str,
        seq: Option<i64>,
        created_at: Option<i64>,
    ) {
        let Some(seq) = seq else { return };
        let Some(created_at) = created_at else { return };
        for pending in self.pending_ws.values_mut() {
            if let PendingWs::PublishAttachment {
                channel: pending_channel,
                attachment_id: pending_id,
                observed,
                ..
            } = pending
                && pending_channel == channel
                && pending_id == attachment_id
                && observed.is_none()
            {
                *observed = Some((seq, created_at));
                break;
            }
        }
    }

    fn on_ws_response(&mut self, event: Value) {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "history" => self.on_history_event(event),
            "result" => {
                let Some(id) = event.get("request").and_then(Value::as_str) else {
                    return;
                };
                let id = id.to_owned();
                let ok = event.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let message = event
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let Some(pending) = self.pending_ws.remove(&id) else {
                    // Result for a History event already processed; ignore.
                    return;
                };
                match pending {
                    PendingWs::SendText {
                        reply, observed, ..
                    } => {
                        if let Some(reply) = reply {
                            let result = if ok {
                                Ok(SendReceipt {
                                    seq: observed.map(|(seq, _)| seq),
                                    created_at: observed.map(|(_, created_at)| created_at),
                                })
                            } else {
                                Err(from_server_message(message))
                            };
                            let _ = reply.send(result);
                        }
                    }
                    PendingWs::PublishAttachment {
                        reply, observed, ..
                    } => {
                        if let Some(reply) = reply {
                            let result = if ok {
                                Ok(SendReceipt {
                                    seq: observed.map(|(seq, _)| seq),
                                    created_at: observed.map(|(_, created_at)| created_at),
                                })
                            } else {
                                Err(from_server_message(message))
                            };
                            let _ = reply.send(result);
                        }
                    }
                    PendingWs::History { scope, .. } => {
                        let matches = self.op_request_id(scope).as_deref() == Some(id.as_str());
                        if !matches {
                            return;
                        }
                        if ok {
                            self.fail_op_error(
                                scope,
                                ChatError::Protocol("服务器未返回历史数据".into()),
                            );
                        } else {
                            let error = if message.is_empty() {
                                ChatError::Server {
                                    status: None,
                                    message: "历史加载失败".into(),
                                }
                            } else {
                                super::error::from_server_message(message)
                            };
                            self.fail_op_error(scope, error);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn on_history_event(&mut self, event: Value) {
        let Some(id) = event.get("request").and_then(Value::as_str) else {
            return;
        };
        let id = id.to_owned();
        let Some(PendingWs::History { scope, .. }) = self.pending_ws.get(&id) else {
            return;
        };
        let scope = *scope;
        self.pending_ws.remove(&id);
        let Some(op) = self.op(scope) else {
            return;
        };
        if op.request_id != id {
            return;
        }
        let mode = op.mode;
        let op_channel = op.channel.clone();
        let scope_matches = event
            .get("scope")
            .and_then(Value::as_str)
            .is_some_and(|value| value == scope_name(scope));
        let event_channel = event.get("channel").and_then(Value::as_str);
        if !scope_matches || (scope == ChatScope::Channel && event_channel != op_channel.as_deref())
        {
            self.fail_op_error(
                scope,
                ChatError::Protocol("服务器历史响应与请求不一致".into()),
            );
            return;
        }
        let messages_value = match event.get("messages").and_then(Value::as_array) {
            Some(messages) => messages,
            None => {
                self.fail_op_error(scope, ChatError::Protocol("服务器历史响应无效".into()));
                return;
            }
        };
        let mut messages = Vec::with_capacity(messages_value.len());
        for value in messages_value {
            match parse_history_message(value, scope, op_channel.as_deref()) {
                Ok(message) => messages.push(message),
                Err(error) => {
                    self.fail_op_error(scope, error);
                    return;
                }
            }
        }
        let next = event
            .get("next")
            .and_then(Value::as_str)
            .map(|value| HistoryCursor::new(value.to_owned()));
        match mode {
            HistoryMode::CatchUp => {
                let max_pages = self.options.catch_up_max_pages;
                let result = self
                    .timeline_mut(scope)
                    .stage_catch_up_page(messages, next, max_pages);
                match result {
                    Ok(CatchUpOutcome::Continue(cursor)) => {
                        self.continue_catch_up(scope, cursor);
                    }
                    Ok(CatchUpOutcome::Done) => {
                        let added = self.timeline_mut(scope).finish_catch_up_merge();
                        let page = HistoryPage {
                            added,
                            has_older: self.page_has_older(scope),
                        };
                        self.finish_op(scope, Ok(page));
                    }
                    Ok(CatchUpOutcome::Truncated) => {
                        let window = self.timeline_mut(scope).finish_catch_up_truncate();
                        let page = HistoryPage {
                            added: window,
                            has_older: self.page_has_older(scope),
                        };
                        self.finish_op(scope, Ok(page));
                    }
                    Err(error) => {
                        self.fail_op_error(scope, error);
                    }
                }
            }
            HistoryMode::Initial | HistoryMode::Refresh | HistoryMode::Older => {
                let timeline = self.timeline_mut(scope);
                let replace_cursor = match mode {
                    HistoryMode::Initial => !timeline.has_loaded || timeline.older_cursor.is_none(),
                    HistoryMode::Older => true,
                    HistoryMode::Refresh => !timeline.has_loaded,
                    HistoryMode::CatchUp => false,
                };
                let result = timeline.merge_history_page(messages, next, replace_cursor);
                match result {
                    Ok(added) => {
                        let timeline = self.timeline_mut(scope);
                        timeline.set_status(TimelineStatus::Ready);
                        timeline.set_error(None);
                        if matches!(mode, HistoryMode::Initial)
                            && timeline
                                .pending_anchors
                                .as_ref()
                                .is_some_and(|anchors| anchors.is_empty())
                        {
                            // A loaded-but-empty timeline catches up by fetching
                            // the latest page; it has no older known boundary.
                            timeline.pending_anchors = None;
                            timeline.gap_warning = false;
                        }
                        if timeline.pending_anchors.is_none() {
                            timeline.gap_warning = false;
                        }
                        if matches!(mode, HistoryMode::Initial | HistoryMode::Refresh) {
                            timeline.catch_up_truncated = false;
                        }
                        let page = HistoryPage {
                            added,
                            has_older: timeline.older_cursor.is_some(),
                        };
                        self.finish_op(scope, Ok(page));
                    }
                    Err(error) => {
                        self.fail_op_error(scope, error);
                    }
                }
            }
        }
    }

    fn finish_op(&mut self, scope: ChatScope, result: Result<HistoryPage, ChatError>) {
        if let Some(op) = self.take_op(scope) {
            self.pending_ws.remove(&op.request_id);
            self.publish();
            if let Some(reply) = op.reply {
                let _ = reply.send(result);
            }
        }
        self.resolve_waiters(scope);
    }

    fn on_command(&mut self, command: ChatCommand) {
        // Reconcile against the latest public status before validating so a
        // command racing with a snapshot/connected notice sees current state.
        self.sync_from_status();
        match command {
            ChatCommand::WaitLoaded { scope, reply } => self.handle_wait_loaded(scope, reply),
            ChatCommand::LoadOlder { scope, reply } => {
                self.handle_load_older_with_reply(scope, reply)
            }
            ChatCommand::Refresh { scope, reply } => self.handle_refresh(scope, reply),
            ChatCommand::SendText { scope, text, reply } => {
                self.handle_send_text(scope, text, reply)
            }
            ChatCommand::PublishAttachment {
                channel,
                attachment_id,
                caption,
                reply,
            } => self.handle_publish(channel, attachment_id, caption, reply),
            ChatCommand::Limits { reply } => self.handle_limits(reply),
            ChatCommand::Upload { upload, reply } => self.handle_upload(upload, reply),
            ChatCommand::Download {
                channel,
                id,
                target,
                reply,
            } => self.handle_download(channel, id, target, reply),
            ChatCommand::Thumbnail { channel, id, reply } => {
                self.handle_bytes(channel, id, reply, false)
            }
            ChatCommand::Preview { channel, id, reply } => {
                self.handle_bytes(channel, id, reply, true)
            }
        }
    }

    fn connected_view(&mut self) -> Result<View, ChatError> {
        let view = read_view(&self.runtime);
        if !view.connected {
            return Err(match view.phase.as_str() {
                "reconnecting" | "connected" => ChatError::Reconnecting,
                _ => ChatError::NotConnected,
            });
        }
        if view.generation != self.generation || !self.chat_history {
            self.apply_view(view.clone());
            self.publish();
        }
        Ok(view)
    }

    fn validate_history_allowed(&self, scope: ChatScope) -> Result<(), ChatError> {
        if !self.chat_history {
            return Err(ChatError::UnsupportedHistory);
        }
        if scope == ChatScope::Channel {
            if self.active_channel.is_none() {
                return Err(ChatError::ChannelChanged);
            }
            if !self.capabilities.read_messages {
                return Err(ChatError::Permission("没有读取此频道消息的权限".into()));
            }
        }
        Ok(())
    }

    fn handle_wait_loaded(
        &mut self,
        scope: ChatScope,
        reply: oneshot::Sender<Result<(), ChatError>>,
    ) {
        if let Err(error) = self.connected_view() {
            let _ = reply.send(Err(error));
            return;
        }
        if !self.chat_history {
            let _ = reply.send(Err(ChatError::UnsupportedHistory));
            return;
        }
        if scope == ChatScope::Channel && !self.capabilities.read_messages {
            let _ = reply.send(Err(ChatError::Permission(
                "没有读取此频道消息的权限".into(),
            )));
            return;
        }
        let terminal = match self.timeline(scope).status {
            TimelineStatus::Ready => Some(Ok(())),
            TimelineStatus::Unsupported => Some(Err(ChatError::UnsupportedHistory)),
            TimelineStatus::PermissionDenied => Some(Err(ChatError::Permission(
                "没有读取此频道消息的权限".into(),
            ))),
            TimelineStatus::Error => {
                Some(Err(self.timeline(scope).last_error.clone().unwrap_or_else(
                    || ChatError::Protocol("历史加载失败".into()),
                )))
            }
            TimelineStatus::Idle
            | TimelineStatus::LoadingLatest
            | TimelineStatus::CatchingUp
            | TimelineStatus::LoadingOlder => None,
        };
        match terminal {
            Some(outcome) => {
                let _ = reply.send(outcome);
            }
            None => self.waiters_mut(scope).push(reply),
        }
    }

    fn handle_refresh(
        &mut self,
        scope: ChatScope,
        reply: oneshot::Sender<Result<HistoryPage, ChatError>>,
    ) {
        if let Err(error) = self.connected_view() {
            let _ = reply.send(Err(error));
            return;
        }
        if !self.chat_history {
            let _ = reply.send(Err(ChatError::UnsupportedHistory));
            return;
        }
        if scope == ChatScope::Channel && !self.capabilities.read_messages {
            let _ = reply.send(Err(ChatError::Permission(
                "没有读取此频道消息的权限".into(),
            )));
            return;
        }
        if self.op(scope).is_some() {
            let _ = reply.send(Err(ChatError::Busy("历史请求正在进行，请稍后重试".into())));
            return;
        }
        let timeline = self.timeline(scope);
        let busy = matches!(
            timeline.status,
            TimelineStatus::LoadingLatest
                | TimelineStatus::CatchingUp
                | TimelineStatus::LoadingOlder
        );
        if busy {
            let _ = reply.send(Err(ChatError::Busy("历史仍在加载，请稍后重试".into())));
            return;
        }
        if timeline
            .pending_anchors
            .as_ref()
            .is_some_and(|anchors| !anchors.is_empty())
            && (timeline.status == TimelineStatus::Error || timeline.gap_warning)
        {
            self.start_catch_up(scope, Some(reply));
        } else {
            self.start_latest(scope, HistoryMode::Refresh, Some(reply));
        }
    }

    fn handle_send_text(
        &mut self,
        scope: ChatScope,
        text: String,
        reply: oneshot::Sender<Result<SendReceipt, ChatError>>,
    ) {
        if let Err(error) = self.connected_view() {
            let _ = reply.send(Err(error));
            return;
        }
        if text.trim().is_empty() || text.len() > 4000 {
            let _ = reply.send(Err(ChatError::TextInvalid("消息需 1–4000 字节".into())));
            return;
        }
        match scope {
            ChatScope::Channel => {
                if self.active_channel.is_none() {
                    let _ = reply.send(Err(ChatError::ChannelChanged));
                    return;
                }
                if !self.capabilities.channel_text {
                    let _ = reply.send(Err(ChatError::Permission("没有发送频道消息的权限".into())));
                    return;
                }
            }
            ChatScope::Server => {
                if !self.capabilities.server_text {
                    let _ = reply.send(Err(ChatError::Permission(
                        "没有发送服务器消息的权限".into(),
                    )));
                    return;
                }
            }
        }
        let request_id = self.next_request();
        let channel = (scope == ChatScope::Channel)
            .then(|| self.active_channel.clone())
            .flatten();
        let command = json!({
            "type": "text",
            "request": request_id,
            "scope": scope_name(scope),
            "text": text,
        });
        self.pending_ws.insert(
            request_id.clone(),
            PendingWs::SendText {
                scope,
                channel,
                text,
                observed: None,
                reply: Some(reply),
                deadline: Instant::now() + WS_REQUEST_TIMEOUT,
            },
        );
        if let Err(error) = self.send_ws(&request_id, command)
            && let Some(PendingWs::SendText { reply, .. }) = self.pending_ws.remove(&request_id)
            && let Some(reply) = reply
        {
            let _ = reply.send(Err(error));
        }
    }

    fn handle_publish(
        &mut self,
        channel: String,
        attachment_id: String,
        caption: String,
        reply: oneshot::Sender<Result<SendReceipt, ChatError>>,
    ) {
        if let Err(error) = self.connected_view() {
            let _ = reply.send(Err(error));
            return;
        }
        if !self.chat_history {
            let _ = reply.send(Err(ChatError::AttachmentsUnsupported));
            return;
        }
        if self.active_channel.as_deref() != Some(channel.as_str()) {
            let _ = reply.send(Err(ChatError::ChannelChanged));
            return;
        }
        if !self.capabilities.channel_text || !self.capabilities.attach_files {
            let _ = reply.send(Err(ChatError::Permission(
                "没有发送附件的权限，请管理员授权".into(),
            )));
            return;
        }
        if caption.len() > 4000 {
            let _ = reply.send(Err(ChatError::TextInvalid(
                "消息长度不能超过 4000 字节".into(),
            )));
            return;
        }
        if attachment_id.trim().is_empty() {
            let _ = reply.send(Err(ChatError::AttachmentNotReady(
                "附件不存在、尚未上传完成、不属于你或已发布".into(),
            )));
            return;
        }
        let request_id = self.next_request();
        let command = json!({
            "type": "attachment",
            "request": request_id,
            "file": attachment_id,
            "text": caption,
        });
        self.pending_ws.insert(
            request_id.clone(),
            PendingWs::PublishAttachment {
                channel,
                attachment_id,
                observed: None,
                reply: Some(reply),
                deadline: Instant::now() + WS_REQUEST_TIMEOUT,
            },
        );
        if self.send_ws(&request_id, command).is_err()
            && let Some(PendingWs::PublishAttachment { reply, .. }) =
                self.pending_ws.remove(&request_id)
            && let Some(reply) = reply
        {
            let _ = reply.send(Err(ChatError::NotConnected));
        }
    }

    fn require_current_channel(&mut self, channel: &str) -> Result<(), ChatError> {
        let _ = self.connected_view()?;
        if !self.chat_history {
            return Err(ChatError::AttachmentsUnsupported);
        }
        if self.active_channel.as_deref() != Some(channel) {
            return Err(ChatError::ChannelChanged);
        }
        Ok(())
    }

    fn handle_limits(&mut self, reply: oneshot::Sender<Result<AttachmentLimits, ChatError>>) {
        let channel = match self.active_channel.clone() {
            Some(channel) => channel,
            None => {
                let _ = reply.send(Err(ChatError::ChannelChanged));
                return;
            }
        };
        if let Err(error) = self.require_current_channel(&channel) {
            let _ = reply.send(Err(error));
            return;
        }
        if !self.capabilities.channel_text || !self.capabilities.attach_files {
            let _ = reply.send(Err(ChatError::Permission(
                "没有发送附件的权限，请管理员授权".into(),
            )));
            return;
        }
        let http = match self.http() {
            Ok(http) => http,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let state = Arc::new(TransferState::new(0));
        let guard =
            self.runtime
                .transfers
                .register(self.generation, channel.clone(), state.clone());
        let cancel = guard.token.clone();
        let handle = self.handle.clone();
        handle.spawn(async move {
            let _guard = guard;
            let result = tokio::select! {
                _ = cancel.cancelled() => Err(state.cancel_error()),
                result = http.fetch_limits(&channel, &cancel) => result,
            };
            let result = map_cancel(result, &state, &cancel);
            let _ = reply.send(result);
        });
    }

    fn handle_upload(
        &mut self,
        upload: AttachmentUpload,
        reply: oneshot::Sender<Result<UploadHandle, ChatError>>,
    ) {
        let channel = match self.active_channel.clone() {
            Some(channel) => channel,
            None => {
                let _ = reply.send(Err(ChatError::ChannelChanged));
                return;
            }
        };
        if let Err(error) = self.require_current_channel(&channel) {
            let _ = reply.send(Err(error));
            return;
        }
        if !self.capabilities.channel_text || !self.capabilities.attach_files {
            let _ = reply.send(Err(ChatError::Permission(
                "没有发送附件的权限，请管理员授权".into(),
            )));
            return;
        }
        if let Err(error) = validate_attachment_name(&upload.name) {
            let _ = reply.send(Err(error));
            return;
        }
        let http = match self.http() {
            Ok(http) => http,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let state = Arc::new(TransferState::new(upload.source.byte_len().unwrap_or(0)));
        let outcome = Arc::new(Outcome::<UploadedAttachment>::new());
        let guard =
            self.runtime
                .transfers
                .register(self.generation, channel.clone(), state.clone());
        let cancel = guard.token.clone();
        let task_cancel = cancel.clone();
        let handle = self.handle.clone();
        let task_state = state.clone();
        let task_outcome = outcome.clone();
        let task_channel = channel.clone();
        handle.spawn(async move {
            let _guard = guard;
            let result = http
                .upload_attachment(
                    &task_channel,
                    upload,
                    task_state.clone(),
                    task_cancel.clone(),
                )
                .await;
            let result = map_cancel(result, &task_state, &task_cancel);
            let result = match result {
                Ok(info) => {
                    task_state.set_phase(TransferPhase::Done);
                    Ok(UploadedAttachment {
                        channel: task_channel,
                        info,
                    })
                }
                Err(error) => {
                    task_state.fail(&error);
                    Err(error)
                }
            };
            task_outcome.set(result);
        });
        let _ = reply.send(Ok(UploadHandle {
            progress: state,
            cancel,
            outcome,
            shutdown: self.runtime.cancel.clone(),
        }));
    }

    fn expected_attachment_size(&self, channel: &str, id: &str) -> Option<u64> {
        self.timeline.latest_attachment_size(channel, id)
    }

    fn handle_download(
        &mut self,
        channel: String,
        id: String,
        target: DownloadTarget,
        reply: oneshot::Sender<Result<DownloadHandle, ChatError>>,
    ) {
        if let Err(error) = self.require_current_channel(&channel) {
            let _ = reply.send(Err(error));
            return;
        }
        if !self.capabilities.read_messages {
            let _ = reply.send(Err(ChatError::Permission(
                "没有读取此频道附件的权限".into(),
            )));
            return;
        }
        let http = match self.http() {
            Ok(http) => http,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let expected_size = self.expected_attachment_size(&channel, &id);
        let state = Arc::new(TransferState::new(expected_size.unwrap_or(0)));
        let outcome = Arc::new(Outcome::<DownloadedFile>::new());
        let guard =
            self.runtime
                .transfers
                .register(self.generation, channel.clone(), state.clone());
        let cancel = guard.token.clone();
        let task_cancel = cancel.clone();
        let handle = self.handle.clone();
        let task_state = state.clone();
        let task_outcome = outcome.clone();
        handle.spawn(async move {
            let _guard = guard;
            let result = http
                .download_original(
                    &channel,
                    &id,
                    target,
                    expected_size,
                    task_state.clone(),
                    task_cancel.clone(),
                )
                .await;
            let result = map_cancel(result, &task_state, &task_cancel);
            let result = match result {
                Ok(file) => {
                    task_state.set_phase(TransferPhase::Done);
                    Ok(file)
                }
                Err(error) => {
                    task_state.fail(&error);
                    Err(error)
                }
            };
            task_outcome.set(result);
        });
        let _ = reply.send(Ok(DownloadHandle {
            progress: state,
            cancel,
            outcome,
            shutdown: self.runtime.cancel.clone(),
        }));
    }

    fn handle_bytes(
        &mut self,
        channel: String,
        id: String,
        reply: oneshot::Sender<Result<AttachmentBytes, ChatError>>,
        preview: bool,
    ) {
        if let Err(error) = self.require_current_channel(&channel) {
            let _ = reply.send(Err(error));
            return;
        }
        if !self.capabilities.read_messages {
            let _ = reply.send(Err(ChatError::Permission(
                "没有读取此频道附件的权限".into(),
            )));
            return;
        }
        let http = match self.http() {
            Ok(http) => http,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let state = Arc::new(TransferState::new(0));
        let guard =
            self.runtime
                .transfers
                .register(self.generation, channel.clone(), state.clone());
        let cancel = guard.token.clone();
        let handle = self.handle.clone();
        handle.spawn(async move {
            let _guard = guard;
            let result = tokio::select! {
                _ = cancel.cancelled() => Err(state.cancel_error()),
                result = async {
                    if preview {
                        http.fetch_preview(&channel, &id, &cancel).await
                    } else {
                        http.fetch_thumbnail(&channel, &id, &cancel).await
                    }
                } => result,
            };
            let result = map_cancel(result, &state, &cancel);
            let _ = reply.send(result);
        });
    }
}

// Extra state fields for channel-change detection, kept in an impl block so the
// main struct definition above stays readable.
impl Actor {
    fn handle_load_older_with_reply(
        &mut self,
        scope: ChatScope,
        reply: oneshot::Sender<Result<HistoryPage, ChatError>>,
    ) {
        if let Err(error) = self.connected_view() {
            let _ = reply.send(Err(error));
            return;
        }
        if let Err(error) = self.validate_history_allowed(scope) {
            let _ = reply.send(Err(error));
            return;
        }
        if self.op(scope).is_some() {
            let _ = reply.send(Err(ChatError::Busy("历史请求正在进行，请稍后重试".into())));
            return;
        }
        match self.timeline(scope).status {
            TimelineStatus::Ready => {}
            TimelineStatus::Unsupported => {
                let _ = reply.send(Err(ChatError::UnsupportedHistory));
                return;
            }
            TimelineStatus::PermissionDenied => {
                let _ = reply.send(Err(ChatError::Permission(
                    "没有读取此频道消息的权限".into(),
                )));
                return;
            }
            TimelineStatus::Error => {
                let _ = reply.send(Err(self
                    .timeline(scope)
                    .last_error
                    .clone()
                    .unwrap_or_else(|| ChatError::Protocol("历史加载失败".into()))));
                return;
            }
            _ => {
                let _ = reply.send(Err(ChatError::Busy("历史仍在加载，请等待加载完成".into())));
                return;
            }
        }
        let Some(cursor) = self.timeline(scope).older_cursor.clone() else {
            let _ = reply.send(Ok(HistoryPage {
                added: Vec::new(),
                has_older: false,
            }));
            return;
        };
        self.start_older(scope, cursor, reply);
    }
}

fn map_cancel<T>(
    result: Result<T, ChatError>,
    state: &TransferState,
    cancel: &CancellationToken,
) -> Result<T, ChatError> {
    match result {
        Err(ChatError::Cancelled) if cancel.is_cancelled() => Err(state.cancel_error()),
        other => other,
    }
}

fn parse_history_message(
    value: &Value,
    scope: ChatScope,
    channel: Option<&str>,
) -> Result<NewMessage, ChatError> {
    let seq = value
        .get("seq")
        .and_then(Value::as_i64)
        .ok_or_else(|| ChatError::Protocol("服务器历史消息缺少序号".into()))?;
    let created_at = value
        .get("created_at")
        .and_then(Value::as_i64)
        .ok_or_else(|| ChatError::Protocol("服务器历史消息缺少时间".into()))?;
    let uid = value
        .get("uid")
        .and_then(Value::as_str)
        .ok_or_else(|| ChatError::Protocol("服务器历史消息缺发送者".into()))?
        .to_owned();
    let nickname = value
        .get("nickname")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let attachment = match value.get("attachment") {
        Some(Value::Null) | None => None,
        Some(attachment) => Some(parse_attachment_info(attachment)?),
    };
    Ok(NewMessage {
        seq: Some(seq),
        created_at: Some(created_at),
        uid,
        nickname,
        text,
        channel: match scope {
            ChatScope::Channel => Some(
                channel
                    .ok_or_else(|| ChatError::Protocol("频道历史缺少频道".into()))?
                    .to_owned(),
            ),
            ChatScope::Server => None,
        },
        attachment,
    })
}

fn scope_name(scope: ChatScope) -> &'static str {
    match scope {
        ChatScope::Channel => "channel",
        ChatScope::Server => "server",
    }
}

// Keep PREVIEW_MAX_BYTES referenced from the transport constants so future
// preview sizing changes stay in one place.
const _: usize = PREVIEW_MAX_BYTES;
