//! User-facing chat errors. Every `Display` string is safe to print: it never
//! contains the server address, session token, ticket URL, or raw protocol
//! payloads.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatError {
    NotConnected,
    Reconnecting,
    /// The control connection ended; no message was in flight.
    ConnectionLost(String),
    /// A send/publish was in flight when the connection ended. The server may
    /// have persisted it; the client must not auto-retry.
    ResultUnknown(String),
    UnsupportedHistory,
    /// `chat_history=false` (old server): attachment features are disabled.
    AttachmentsUnsupported,
    Permission(String),
    RateLimited(String),
    TextInvalid(String),
    AttachmentTooLarge {
        limit: u64,
        actual: u64,
        message: String,
    },
    InvalidImage(String),
    SessionExpired,
    SessionUnavailable,
    ChannelChanged,
    NotFound(String),
    UnsupportedPreview,
    AttachmentNotReady(String),
    Busy(String),
    StorageFull(String),
    Cancelled,
    Timeout,
    Tls(String),
    Network(String),
    Protocol(String),
    Io(String),
    Server {
        status: Option<u16>,
        message: String,
    },
}

impl ChatError {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    /// True when retrying the same high-level operation might succeed without
    /// the caller changing state. Sends/publishes are never auto-retried by
    /// the library even when this is true.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::RateLimited(_)
                | Self::Busy(_)
                | Self::Timeout
                | Self::Network(_)
                | Self::Reconnecting
                | Self::SessionExpired
                | Self::Server {
                    status: Some(503),
                    ..
                }
                | Self::Server {
                    status: Some(507),
                    ..
                }
        )
    }

    pub(crate) fn result_unknown() -> Self {
        Self::ResultUnknown("连接已断开，发送结果未确认，请查看最新历史".into())
    }
}

pub(crate) fn human_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB && bytes.is_multiple_of(GIB) {
        format!("{} GiB", bytes / GIB)
    } else if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= KIB && bytes.is_multiple_of(KIB) {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} 字节")
    }
}

pub(crate) fn from_server_message(message: String) -> ChatError {
    let text = message.trim().to_owned();
    if text.contains("发送过于频繁") {
        return ChatError::RateLimited(text);
    }
    if text.contains("服务器存储空间不足") {
        return ChatError::StorageFull(text);
    }
    if text.contains("附件不存在、尚未上传完成") {
        return ChatError::AttachmentNotReady(text);
    }
    if text.contains("图片无法解析") {
        return ChatError::InvalidImage(text);
    }
    if text.contains("权限") || text.contains("管理员授权") || text.contains("没有读取此频道")
    {
        return ChatError::Permission(text);
    }
    if text.contains("消息需") || text.contains("消息长度") {
        return ChatError::TextInvalid(text);
    }
    if text.contains("超过大小上限") {
        return ChatError::Server {
            status: None,
            message: text,
        };
    }
    ChatError::Server {
        status: None,
        message: if text.is_empty() {
            "服务器操作失败".into()
        } else {
            text
        },
    }
}

impl std::fmt::Display for ChatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConnected => f.write_str("尚未连接服务器"),
            Self::Reconnecting => f.write_str("正在重连，请稍后重试"),
            Self::ConnectionLost(message) => f.write_str(if message.is_empty() {
                "连接已断开"
            } else {
                message
            }),
            Self::ResultUnknown(message) => f.write_str(if message.is_empty() {
                "连接已断开，发送结果未确认，请查看最新历史"
            } else {
                message
            }),
            Self::UnsupportedHistory => {
                f.write_str("此服务器不支持聊天记录（chat_history=false），仅实时消息可用")
            }
            Self::AttachmentsUnsupported => f.write_str("此服务器版本过旧，不支持附件"),
            Self::Permission(message) => f.write_str(if message.is_empty() {
                "没有此操作的权限，请确认当前频道与权限"
            } else {
                message
            }),
            Self::RateLimited(message) => f.write_str(if message.is_empty() {
                "发送过于频繁，请稍后再试"
            } else {
                message
            }),
            Self::TextInvalid(message) => f.write_str(if message.is_empty() {
                "消息长度不符合要求"
            } else {
                message
            }),
            Self::AttachmentTooLarge {
                limit,
                actual,
                message,
            } => {
                if message.contains("请上传到频道文件") {
                    f.write_str(message)
                } else {
                    write!(
                        f,
                        "附件超过大小上限（当前上限 {}，文件 {}），请上传到频道文件",
                        human_bytes(*limit),
                        human_bytes(*actual)
                    )
                }
            }
            Self::InvalidImage(message) => {
                if message.contains("请上传到频道文件") {
                    f.write_str(message)
                } else if message.is_empty() {
                    f.write_str("图片无法解析或尺寸超过限制，请压缩后重试；大文件请上传到频道文件")
                } else {
                    write!(f, "{message}；大文件请上传到频道文件")
                }
            }
            Self::SessionExpired => f.write_str("登录会话已失效，请重新连接后再试"),
            Self::SessionUnavailable => f.write_str("服务器未提供文件会话凭证，无法使用附件功能"),
            Self::ChannelChanged => f.write_str("频道已切换，操作已取消，请重试"),
            Self::NotFound(message) => f.write_str(if message.is_empty() {
                "附件不存在，可能已被清理"
            } else {
                message
            }),
            Self::UnsupportedPreview => f.write_str("该附件没有可预览的图片，请下载查看"),
            Self::AttachmentNotReady(message) => f.write_str(if message.is_empty() {
                "附件不存在、尚未上传完成、不属于你或已发布"
            } else {
                message
            }),
            Self::Busy(message) => f.write_str(if message.is_empty() {
                "操作正在进行，请稍后重试"
            } else {
                message
            }),
            Self::StorageFull(message) => f.write_str(if message.is_empty() {
                "服务器存储空间不足，文件未保存"
            } else {
                message
            }),
            Self::Cancelled => f.write_str("已取消"),
            Self::Timeout => f.write_str("操作超时，请稍后重试"),
            Self::Tls(message) => f.write_str(if message.is_empty() {
                "服务器证书校验失败，已拒绝操作"
            } else {
                message
            }),
            Self::Network(message) => f.write_str(if message.is_empty() {
                "网络连接失败，请稍后重试"
            } else {
                message
            }),
            Self::Protocol(message) => f.write_str(if message.is_empty() {
                "服务器响应格式无效"
            } else {
                message
            }),
            Self::Io(message) => f.write_str(if message.is_empty() {
                "本地文件操作失败"
            } else {
                message
            }),
            Self::Server { message, .. } => f.write_str(if message.is_empty() {
                "服务器操作失败"
            } else {
                message
            }),
        }
    }
}

impl std::error::Error for ChatError {}
