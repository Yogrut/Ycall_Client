//! Ycall control core: device identity, local settings/bookmarks, server pins
//! and the Server control session. This crate has no UI dependency.
pub mod chat;
mod command;
pub mod connection;
mod fs;
pub mod identity;
pub mod models;
mod pins;
pub mod protection;
pub mod reconnect;
pub mod settings;
pub mod tls;

pub use chat::{
    AttachmentBytes, AttachmentInfo, AttachmentKind, AttachmentLimits, AttachmentUpload,
    ChatCapabilities, ChatError, ChatHandle, ChatMessage, ChatOptions, ChatScope, ChatSnapshot,
    DownloadHandle, DownloadTarget, DownloadedFile, HistoryCursor, HistoryPage, MessageKey,
    SendReceipt, ThumbnailInfo, TimelineState, TimelineStatus, TransferPhase, UploadHandle,
    UploadProgress, UploadSource, UploadedAttachment,
};
pub use command::Command;
pub use connection::{
    Connection, ConnectionEvent, DEFAULT_CONTROL_PORT, Options, ServerIdentityChange, Status,
    is_loopback_origin, origin,
};
pub use identity::Identity;
pub use models::{
    Access, Channel, ChannelAccess, ChannelKind, Member, Permissions, ServerInfo, Snapshot,
    TextMessage, VoiceEndpoint,
};
pub use protection::{KeyProtection, platform};
pub use reconnect::{ReconnectPolicy, ReconnectStatus};
pub use settings::{
    Bookmark, bookmark_id, bookmark_options, credentials, load_bookmarks, save_bookmark,
};
pub use tls::{
    DEFAULT_TRUST_CONFIRM_TIMEOUT, IdentityChangeKind, TrustConfirm, TrustNotice, TrustPrompt,
    TrustPromptKind,
};
