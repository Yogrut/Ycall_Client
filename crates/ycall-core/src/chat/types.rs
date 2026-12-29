//! Public chat models shared by the core, the CLI and future GPUI views.
use super::ChatError;
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatScope {
    Channel,
    Server,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MessageKey {
    Seq(i64),
    Local(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Image,
    Video,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbnailInfo {
    pub mime: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentInfo {
    pub id: String,
    pub name: String,
    pub size: u64,
    /// Server Unix seconds (not milliseconds).
    pub created: Option<i64>,
    pub kind: Option<AttachmentKind>,
    pub mime: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub thumbnail: Option<ThumbnailInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub key: MessageKey,
    pub seq: Option<i64>,
    pub created_at: Option<i64>,
    pub uid: String,
    pub nickname: String,
    pub text: String,
    pub channel: Option<String>,
    pub attachment: Option<AttachmentInfo>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatCapabilities {
    pub history: bool,
    pub channel_text: bool,
    pub server_text: bool,
    pub attach_files: bool,
    pub read_messages: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineStatus {
    #[default]
    Idle,
    Unsupported,
    PermissionDenied,
    LoadingLatest,
    CatchingUp,
    LoadingOlder,
    Ready,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryCursor(String);

impl HistoryCursor {
    pub(crate) fn new(value: String) -> Self {
        Self(value)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for HistoryCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Debug)]
pub struct TimelineState {
    pub messages: Arc<[ChatMessage]>,
    pub status: TimelineStatus,
    pub has_older: bool,
    pub older_cursor: Option<HistoryCursor>,
    pub catch_up_truncated: bool,
    pub gap_warning: bool,
    pub last_error: Option<ChatError>,
}

impl Default for TimelineState {
    fn default() -> Self {
        Self {
            messages: Arc::from([]),
            status: TimelineStatus::Idle,
            has_older: false,
            older_cursor: None,
            catch_up_truncated: false,
            gap_warning: false,
            last_error: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ChatSnapshot {
    pub revision: u64,
    pub generation: u64,
    pub chat_history: bool,
    pub active_channel: Option<String>,
    pub capabilities: ChatCapabilities,
    pub channel: TimelineState,
    pub server: TimelineState,
    pub degraded_reason: Option<String>,
}

impl Default for ChatSnapshot {
    fn default() -> Self {
        Self {
            revision: 1,
            generation: 0,
            chat_history: false,
            active_channel: None,
            capabilities: ChatCapabilities::default(),
            channel: TimelineState::default(),
            server: TimelineState::default(),
            degraded_reason: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatOptions {
    /// Page size for initial/older history; clamped to 1..=100.
    pub page_limit: u16,
    /// Maximum backward pages fetched during reconnect catch-up.
    pub catch_up_max_pages: u32,
}

impl ChatOptions {
    pub fn validated(self) -> Self {
        Self {
            page_limit: self.page_limit.clamp(1, 100),
            catch_up_max_pages: self.catch_up_max_pages.max(1),
        }
    }
}

pub const DEFAULT_PAGE_LIMIT: u16 = 50;
pub const DEFAULT_CATCH_UP_MAX_PAGES: u32 = 20;

impl ChatOptions {
    pub fn recommended() -> Self {
        Self {
            page_limit: DEFAULT_PAGE_LIMIT,
            catch_up_max_pages: DEFAULT_CATCH_UP_MAX_PAGES,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPage {
    /// Newly added messages, oldest to newest.
    pub added: Vec<ChatMessage>,
    pub has_older: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendReceipt {
    pub seq: Option<i64>,
    pub created_at: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentLimits {
    pub max_bytes: u64,
    pub upload_bps: u64,
    pub download_bps: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentBytes {
    pub mime: String,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
pub enum UploadSource {
    Path(PathBuf),
    Bytes(Vec<u8>),
}

impl UploadSource {
    pub fn byte_len(&self) -> Option<u64> {
        match self {
            Self::Bytes(bytes) => u64::try_from(bytes.len()).ok(),
            Self::Path(_) => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AttachmentUpload {
    pub source: UploadSource,
    pub name: String,
}

impl AttachmentUpload {
    pub fn from_path(path: impl Into<PathBuf>) -> Result<Self, ChatError> {
        let path = path.into();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| ChatError::Io("文件名无效或无法表示为 UTF-8".into()))?
            .to_owned();
        Ok(Self {
            source: UploadSource::Path(path),
            name,
        })
    }

    pub fn from_bytes(name: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            source: UploadSource::Bytes(bytes.into()),
            name: name.into(),
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadedAttachment {
    pub channel: String,
    pub info: AttachmentInfo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferPhase {
    Checking,
    Uploading,
    Downloading,
    Finalizing,
    Done,
    Cancelled,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadProgress {
    pub phase: TransferPhase,
    pub sent: u64,
    pub total: u64,
}

impl UploadProgress {
    pub fn new(phase: TransferPhase, sent: u64, total: u64) -> Self {
        Self { phase, sent, total }
    }
}

#[derive(Clone, Debug)]
pub struct DownloadTarget {
    pub path: PathBuf,
    pub overwrite: bool,
}

impl DownloadTarget {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            overwrite: false,
        }
    }

    pub fn overwrite(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            overwrite: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadedFile {
    pub path: PathBuf,
    pub size: u64,
}
