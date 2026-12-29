//! Durable chat, history and attachment capabilities for the control session.
//!
//! The module owns no UI, no CLI and no persistent storage. Session tokens,
//! timelines and transfer state live in memory only; `server-pins.json`,
//! `server-certs.json`, `settings.json` and `identity.dpapi` keep their existing
//! formats and are never written by this module.
mod actor;
mod error;
mod http;
mod state;
mod types;

pub use actor::{ChatHandle, DownloadHandle, UploadHandle};
pub use error::ChatError;
pub use types::{
    AttachmentBytes, AttachmentInfo, AttachmentKind, AttachmentLimits, AttachmentUpload,
    ChatCapabilities, ChatMessage, ChatOptions, ChatScope, ChatSnapshot,
    DEFAULT_CATCH_UP_MAX_PAGES, DEFAULT_PAGE_LIMIT, DownloadTarget, DownloadedFile, HistoryCursor,
    HistoryPage, MessageKey, SendReceipt, ThumbnailInfo, TimelineState, TimelineStatus,
    TransferPhase, UploadProgress, UploadSource, UploadedAttachment,
};

pub(crate) use actor::{ChatNotice, ChatRuntime, ChatWsCommand};
pub(crate) use http::valid_session_token;

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

/// Private, in-memory session material shared between the control worker and
/// the chat runtime. The token is never exposed through public status.
#[derive(Default)]
pub(crate) struct SessionSlot {
    generation: u64,
    server_id: String,
    token: Option<Zeroizing<String>>,
}

impl SessionSlot {
    pub(crate) fn set_connected(
        &mut self,
        generation: u64,
        token: Option<String>,
        server_id: String,
    ) {
        self.generation = generation;
        self.server_id = server_id;
        self.token = token.map(Zeroizing::new);
    }

    pub(crate) fn clear_token(&mut self) {
        self.token = None;
    }

    pub(crate) fn snapshot(&self) -> (u64, String, Option<String>) {
        (
            self.generation,
            self.server_id.clone(),
            self.token.as_ref().map(|token| token.as_str().to_owned()),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum CancelReason {
    User = 1,
    Session = 2,
    Channel = 3,
    Shutdown = 4,
}

impl CancelReason {
    fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::User),
            2 => Some(Self::Session),
            3 => Some(Self::Channel),
            4 => Some(Self::Shutdown),
            _ => None,
        }
    }
}

/// Shared progress / cancellation state for one upload or download. Kept
/// separate from the handle's outcome so polling progress never blocks.
pub(crate) struct TransferState {
    sent: AtomicU64,
    total: AtomicU64,
    phase: AtomicU8,
    cancel_reason: AtomicU8,
}

impl TransferState {
    pub(crate) fn new(total: u64) -> Self {
        Self {
            sent: AtomicU64::new(0),
            total: AtomicU64::new(total),
            phase: AtomicU8::new(TransferPhase::Checking as u8),
            cancel_reason: AtomicU8::new(0),
        }
    }

    pub(crate) fn set_total(&self, total: u64) {
        self.total.store(total, Ordering::Release);
    }

    pub(crate) fn add_sent(&self, bytes: u64) {
        self.sent.fetch_add(bytes, Ordering::AcqRel);
    }

    pub(crate) fn set_phase(&self, phase: TransferPhase) {
        self.phase.store(phase as u8, Ordering::Release);
    }

    fn phase(&self) -> TransferPhase {
        match self.phase.load(Ordering::Acquire) {
            0 => TransferPhase::Checking,
            1 => TransferPhase::Uploading,
            2 => TransferPhase::Downloading,
            3 => TransferPhase::Finalizing,
            4 => TransferPhase::Done,
            5 => TransferPhase::Cancelled,
            6 => TransferPhase::Failed,
            _ => TransferPhase::Failed,
        }
    }

    pub(crate) fn progress(&self) -> UploadProgress {
        let phase = self.phase();
        let total = self.total.load(Ordering::Acquire);
        let sent = self.sent.load(Ordering::Acquire);
        UploadProgress { phase, sent, total }
    }

    pub(crate) fn set_cancel_reason(&self, reason: CancelReason) {
        let _ = self.cancel_reason.compare_exchange(
            0,
            reason as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    pub(crate) fn cancel_error(&self) -> ChatError {
        match CancelReason::from_u8(self.cancel_reason.load(Ordering::Acquire)) {
            Some(CancelReason::Channel) => ChatError::ChannelChanged,
            Some(CancelReason::Session) | Some(CancelReason::Shutdown) => ChatError::SessionExpired,
            _ => ChatError::Cancelled,
        }
    }

    pub(crate) fn fail(&self, error: &ChatError) {
        if error.is_cancelled()
            || matches!(error, ChatError::ChannelChanged | ChatError::SessionExpired)
        {
            self.set_phase(TransferPhase::Cancelled);
        } else {
            self.set_phase(TransferPhase::Failed);
        }
    }
}

/// RAII registration so channel switch / reconnect can cancel in-flight HTTP.
pub(crate) struct TransferGuard {
    id: u64,
    pub(crate) token: CancellationToken,
    registry: std::sync::Arc<TransferRegistry>,
}

impl Drop for TransferGuard {
    fn drop(&mut self) {
        self.registry.remove(self.id);
    }
}

#[derive(Default)]
pub(crate) struct TransferRegistry {
    next_id: AtomicU64,
    active: std::sync::Mutex<Vec<ActiveTransfer>>,
}

type ActiveTransfer = (
    u64,
    u64,
    String,
    CancellationToken,
    std::sync::Arc<TransferState>,
);

impl TransferRegistry {
    pub(crate) fn register(
        self: &std::sync::Arc<Self>,
        generation: u64,
        channel: String,
        state: std::sync::Arc<TransferState>,
    ) -> TransferGuard {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let token = CancellationToken::new();
        self.active.lock().unwrap_or_else(|e| e.into_inner()).push((
            id,
            generation,
            channel,
            token.clone(),
            state.clone(),
        ));
        TransferGuard {
            id,
            token,
            registry: self.clone(),
        }
    }

    fn remove(&self, id: u64) {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(entry, ..)| *entry != id);
    }

    pub(crate) fn cancel_all(&self, reason: CancelReason) {
        for (_, _, _, token, state) in self.active.lock().unwrap_or_else(|e| e.into_inner()).iter()
        {
            state.set_cancel_reason(reason);
            token.cancel();
        }
    }

    pub(crate) fn cancel_channel(&self, channel: &str, reason: CancelReason) {
        for (_, _, active_channel, token, state) in
            self.active.lock().unwrap_or_else(|e| e.into_inner()).iter()
        {
            if active_channel == channel {
                state.set_cancel_reason(reason);
                token.cancel();
            }
        }
    }

    pub(crate) fn cancel_older_generations(&self, generation: u64, reason: CancelReason) {
        for (_, active_generation, _, token, state) in
            self.active.lock().unwrap_or_else(|e| e.into_inner()).iter()
        {
            if *active_generation < generation {
                state.set_cancel_reason(reason);
                token.cancel();
            }
        }
    }
}
