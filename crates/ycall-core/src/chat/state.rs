//! Pure in-memory timeline: ordering, seq dedupe, opaque cursors and reconnect
//! catch-up staging. No I/O or wall-clock dependencies; heavily unit-tested.
use super::{
    AttachmentInfo, ChatError, ChatMessage, HistoryCursor, MessageKey, TimelineState,
    TimelineStatus,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SortKey {
    // Server messages come first in mixed/legacy edge cases; all normal
    // history-capable timelines contain only Server keys.
    Server { created_at: i64, seq: i64 },
    Local(u64),
}

#[derive(Clone, Debug)]
pub(crate) struct NewMessage {
    pub seq: Option<i64>,
    pub created_at: Option<i64>,
    pub uid: String,
    pub nickname: String,
    pub text: String,
    pub channel: Option<String>,
    pub attachment: Option<AttachmentInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CatchUpOutcome {
    Continue(HistoryCursor),
    Done,
    Truncated,
}

#[derive(Debug, Default)]
pub(crate) struct CatchUp {
    anchors: HashSet<i64>,
    staged: BTreeMap<SortKey, ChatMessage>,
    staged_seqs: HashSet<i64>,
    pages: u32,
    next_before: Option<HistoryCursor>,
    oldest_known: Option<SortKey>,
    live: Vec<ChatMessage>,
    live_keys: HashSet<MessageKey>,
}

#[derive(Debug)]
pub(crate) struct Timeline {
    messages: BTreeMap<SortKey, ChatMessage>,
    by_seq: HashMap<i64, SortKey>,
    next_local: u64,
    pub older_cursor: Option<HistoryCursor>,
    pub status: TimelineStatus,
    pub last_error: Option<ChatError>,
    pub has_loaded: bool,
    pub gap_warning: bool,
    pub catch_up_truncated: bool,
    pub pending_anchors: Option<HashSet<i64>>,
    pub catch_up: Option<CatchUp>,
}

impl Default for Timeline {
    fn default() -> Self {
        Self {
            messages: BTreeMap::new(),
            by_seq: HashMap::new(),
            next_local: 0,
            older_cursor: None,
            status: TimelineStatus::Idle,
            last_error: None,
            has_loaded: false,
            gap_warning: false,
            catch_up_truncated: false,
            pending_anchors: None,
            catch_up: None,
        }
    }
}

impl Timeline {
    pub fn anchor_seqs(&self) -> HashSet<i64> {
        self.by_seq.keys().copied().collect()
    }

    /// Freeze the pre-reconnect known-seq set. Must be called before any live
    /// message of the new generation is inserted. A catch-up already in
    /// progress keeps its original anchors.
    pub fn capture_pending_anchors(&mut self) {
        if self.pending_anchors.is_none() && self.has_loaded {
            self.pending_anchors = Some(self.anchor_seqs());
        }
    }

    pub fn set_status(&mut self, status: TimelineStatus) {
        self.status = status;
    }

    pub fn set_error(&mut self, error: Option<ChatError>) {
        self.last_error = error;
    }

    fn insert_server(
        &mut self,
        key: SortKey,
        seq: i64,
        msg: NewMessage,
        existing_attachment: Option<AttachmentInfo>,
    ) -> (MessageKey, bool, ChatMessage) {
        if let Some(existing_key) = self.by_seq.get(&seq).copied()
            && let Some(existing) = self.messages.get_mut(&existing_key)
        {
            if existing.attachment.is_none()
                && let Some(attachment) = existing_attachment
            {
                existing.attachment = Some(attachment);
            }
            return (existing.key, false, existing.clone());
        }
        let chat = ChatMessage {
            key: MessageKey::Seq(seq),
            seq: Some(seq),
            created_at: Some(match key {
                SortKey::Server { created_at, .. } => created_at,
                SortKey::Local(_) => 0,
            }),
            uid: msg.uid,
            nickname: msg.nickname,
            text: msg.text,
            channel: msg.channel,
            attachment: msg.attachment,
        };
        self.messages.insert(key, chat.clone());
        self.by_seq.insert(seq, key);
        (chat.key, true, chat)
    }

    fn insert_local(&mut self, msg: NewMessage) -> (MessageKey, bool, ChatMessage) {
        let local = self.next_local;
        self.next_local = self.next_local.saturating_add(1);
        let key = SortKey::Local(local);
        let chat = ChatMessage {
            key: MessageKey::Local(local),
            seq: None,
            created_at: None,
            uid: msg.uid,
            nickname: msg.nickname,
            text: msg.text,
            channel: msg.channel,
            attachment: msg.attachment,
        };
        self.messages.insert(key, chat.clone());
        (chat.key, true, chat)
    }

    /// Insert a live event. `seq`+`created_at` both present means a server
    /// timeline entry (deduped by seq); otherwise a local-only legacy entry.
    pub fn insert_live(&mut self, msg: NewMessage) -> (MessageKey, bool, ChatMessage) {
        let result = match (msg.seq, msg.created_at) {
            (Some(seq), Some(created_at)) => {
                let key = SortKey::Server { created_at, seq };
                let attachment = msg.attachment.clone();
                self.insert_server(key, seq, msg, attachment)
            }
            _ => self.insert_local(msg),
        };
        if let Some(catch_up) = self.catch_up.as_mut()
            && catch_up.live_keys.insert(result.0)
        {
            catch_up.live.push(result.2.clone());
        }
        result
    }

    /// Merge one server history page (delivered newest→oldest).
    /// `replace_cursor`: initial/older pages replace `older_cursor`; a refresh
    /// of an already loaded timeline keeps the existing older boundary.
    pub fn merge_history_page(
        &mut self,
        page: Vec<NewMessage>,
        next: Option<HistoryCursor>,
        replace_cursor: bool,
    ) -> Result<Vec<ChatMessage>, ChatError> {
        let mut added = Vec::new();
        for msg in page {
            let (Some(seq), Some(created_at)) = (msg.seq, msg.created_at) else {
                return Err(ChatError::Protocol("服务器历史消息缺少序号或时间".into()));
            };
            let key = SortKey::Server { created_at, seq };
            let attachment = msg.attachment.clone();
            let (_, inserted, chat) = self.insert_server(key, seq, msg, attachment);
            if inserted {
                added.push(chat);
            }
        }
        if replace_cursor || self.older_cursor.is_none() {
            self.older_cursor = next;
        }
        self.has_loaded = true;
        added.sort_by_key(sort_key_of);
        Ok(added)
    }

    pub fn start_catch_up(&mut self, anchors: HashSet<i64>) {
        let oldest_known = self.messages.keys().next().copied();
        self.pending_anchors = Some(anchors.clone());
        self.catch_up = Some(CatchUp {
            anchors,
            oldest_known,
            ..CatchUp::default()
        });
        self.status = TimelineStatus::CatchingUp;
        self.last_error = None;
    }

    /// Stage one page fetched newest→oldest during catch-up.
    pub fn stage_catch_up_page(
        &mut self,
        page: Vec<NewMessage>,
        next: Option<HistoryCursor>,
        max_pages: u32,
    ) -> Result<CatchUpOutcome, ChatError> {
        let Some(catch_up) = self.catch_up.as_mut() else {
            return Err(ChatError::Protocol("未开始重连补齐".into()));
        };
        catch_up.pages = catch_up.pages.saturating_add(1);
        let mut hit_anchor = false;
        for msg in page {
            let (Some(seq), Some(created_at)) = (msg.seq, msg.created_at) else {
                return Err(ChatError::Protocol("服务器历史消息缺少序号或时间".into()));
            };
            let key = SortKey::Server { created_at, seq };
            if catch_up.anchors.contains(&seq) {
                hit_anchor = true;
            }
            if self.by_seq.contains_key(&seq) || catch_up.staged_seqs.contains(&seq) {
                continue;
            }
            // Messages at/older than the previously oldest loaded key are already
            // covered by the existing timeline/older cursor. Keep only the newer
            // side so the older cursor remains a clean boundary.
            if catch_up.oldest_known.is_some_and(|oldest| key <= oldest) {
                continue;
            }
            catch_up.staged_seqs.insert(seq);
            catch_up.staged.insert(
                key,
                ChatMessage {
                    key: MessageKey::Seq(seq),
                    seq: Some(seq),
                    created_at: Some(created_at),
                    uid: msg.uid,
                    nickname: msg.nickname,
                    text: msg.text,
                    channel: msg.channel,
                    attachment: msg.attachment,
                },
            );
        }
        catch_up.next_before = next.clone();
        match (hit_anchor, next) {
            (true, _) | (false, None) => Ok(CatchUpOutcome::Done),
            (false, Some(_)) if catch_up.pages >= max_pages.max(1) => Ok(CatchUpOutcome::Truncated),
            (false, Some(next)) => Ok(CatchUpOutcome::Continue(next)),
        }
    }

    /// Merge staged pages into the existing timeline; returns newly inserted
    /// messages in ascending order.
    pub fn finish_catch_up_merge(&mut self) -> Vec<ChatMessage> {
        let mut added = Vec::new();
        let Some(catch_up) = self.catch_up.take() else {
            return added;
        };
        for message in catch_up.staged.into_values() {
            if let Some(seq) = message.seq {
                let key = SortKey::Server {
                    created_at: message.created_at.unwrap_or(0),
                    seq,
                };
                let (_, inserted, chat) =
                    self.insert_server(key, seq, into_new(&message), message.attachment);
                if inserted {
                    added.push(chat);
                }
            }
        }
        added.sort_by_key(sort_key_of);
        self.pending_anchors = None;
        self.gap_warning = false;
        self.catch_up_truncated = false;
        self.last_error = None;
        self.status = TimelineStatus::Ready;
        added
    }

    /// Replace the timeline with the fetched newest window + live messages.
    /// Returns the resulting window in ascending order.
    pub fn finish_catch_up_truncate(&mut self) -> Vec<ChatMessage> {
        let Some(catch_up) = self.catch_up.take() else {
            return Vec::new();
        };
        let mut replacement = Timeline::default();
        for message in catch_up.staged.into_values() {
            if let Some(seq) = message.seq {
                let key = SortKey::Server {
                    created_at: message.created_at.unwrap_or(0),
                    seq,
                };
                let _ = replacement.insert_server(key, seq, into_new(&message), message.attachment);
            }
        }
        for message in catch_up.live {
            let _ = match (message.seq, message.created_at) {
                (Some(seq), Some(created_at)) => {
                    let key = SortKey::Server { created_at, seq };
                    replacement.insert_server(key, seq, into_new(&message), message.attachment)
                }
                _ => replacement.insert_local(into_new(&message)),
            };
        }
        replacement.older_cursor = catch_up.next_before;
        replacement.has_loaded = true;
        replacement.status = TimelineStatus::Ready;
        replacement.catch_up_truncated = true;
        replacement.gap_warning = false;
        replacement.pending_anchors = None;
        replacement.next_local = replacement
            .messages
            .keys()
            .filter_map(|key| match key {
                SortKey::Local(local) => Some(local.saturating_add(1)),
                SortKey::Server { .. } => None,
            })
            .max()
            .unwrap_or(0);
        let window = replacement.snapshot().messages.to_vec();
        *self = replacement;
        window
    }

    pub fn abort_catch_up(&mut self, error: ChatError) {
        self.catch_up = None;
        self.gap_warning = true;
        self.last_error = Some(error);
        self.status = TimelineStatus::Error;
    }

    pub fn clear_for_permission_loss(&mut self) {
        self.messages.clear();
        self.by_seq.clear();
        self.catch_up = None;
        self.older_cursor = None;
        self.has_loaded = false;
        self.gap_warning = false;
        self.catch_up_truncated = false;
        self.pending_anchors = None;
        self.last_error = None;
        self.status = TimelineStatus::PermissionDenied;
    }

    pub fn reset(&mut self) {
        let next_local = self.next_local;
        *self = Self {
            next_local,
            ..Self::default()
        };
    }

    pub fn snapshot(&self) -> TimelineState {
        let messages: Vec<ChatMessage> = self.messages.values().cloned().collect();
        TimelineState {
            messages: Arc::from(messages),
            status: self.status,
            has_older: self.older_cursor.is_some(),
            older_cursor: self.older_cursor.clone(),
            catch_up_truncated: self.catch_up_truncated,
            gap_warning: self.gap_warning,
            last_error: self.last_error.clone(),
        }
    }

    pub fn latest_attachment_size(&self, channel: &str, id: &str) -> Option<u64> {
        self.messages.values().rev().find_map(|message| {
            if message.channel.as_deref() == Some(channel)
                && message
                    .attachment
                    .as_ref()
                    .is_some_and(|attachment| attachment.id == id)
            {
                message
                    .attachment
                    .as_ref()
                    .map(|attachment| attachment.size)
            } else {
                None
            }
        })
    }
}

fn sort_key_of(message: &ChatMessage) -> SortKey {
    match (message.created_at, message.seq) {
        (Some(created_at), Some(seq)) => SortKey::Server { created_at, seq },
        _ => match message.key {
            MessageKey::Local(local) => SortKey::Local(local),
            MessageKey::Seq(seq) => SortKey::Server {
                created_at: message.created_at.unwrap_or(0),
                seq,
            },
        },
    }
}

fn into_new(message: &ChatMessage) -> NewMessage {
    NewMessage {
        seq: message.seq,
        created_at: message.created_at,
        uid: message.uid.clone(),
        nickname: message.nickname.clone(),
        text: message.text.clone(),
        channel: message.channel.clone(),
        attachment: message.attachment.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(seq: i64, created_at: i64, text: &str) -> NewMessage {
        NewMessage {
            seq: Some(seq),
            created_at: Some(created_at),
            uid: "u".into(),
            nickname: "n".into(),
            text: text.into(),
            channel: Some("lobby".into()),
            attachment: None,
        }
    }

    fn history_page(timeline: &mut Timeline, seqs: &[(i64, i64)], next: Option<&str>) {
        let page = seqs
            .iter()
            .map(|(seq, at)| server(*seq, *at, "m"))
            .collect();
        timeline
            .merge_history_page(
                page,
                next.map(|cursor| HistoryCursor::new(cursor.into())),
                true,
            )
            .unwrap();
    }

    #[test]
    fn history_and_live_merge_dedupe_and_sort() {
        let mut t = Timeline::default();
        history_page(&mut t, &[(5, 100), (4, 100), (2, 50)], Some("c1"));
        assert_eq!(
            t.snapshot()
                .messages
                .iter()
                .map(|m| m.seq.unwrap())
                .collect::<Vec<_>>(),
            vec![2, 4, 5]
        );
        // Live duplicate (seq 5) and a new live message (seq 7) arrive.
        let _ = t.insert_live(server(5, 100, "dup"));
        let _ = t.insert_live(server(7, 120, "new"));
        // Older page overlaps seq 4, adds seq 3.
        history_page(&mut t, &[(4, 100), (3, 100)], None);
        assert_eq!(
            t.snapshot()
                .messages
                .iter()
                .map(|m| m.seq.unwrap())
                .collect::<Vec<_>>(),
            vec![2, 3, 4, 5, 7]
        );
        // A live message below the current max inserts in sorted order.
        let _ = t.insert_live(server(6, 110, "middle"));
        assert_eq!(
            t.snapshot()
                .messages
                .iter()
                .map(|m| m.seq.unwrap())
                .collect::<Vec<_>>(),
            vec![2, 3, 4, 5, 6, 7]
        );
    }

    #[test]
    fn catch_up_stops_at_old_anchor_and_preserves_older_cursor() {
        let mut t = Timeline::default();
        history_page(&mut t, &[(5, 100), (4, 90)], Some("oldest"));
        let anchors = t.anchor_seqs();
        t.start_catch_up(anchors);
        // Page 1 (newest) does not reach an old anchor. Note seq gaps are normal.
        let outcome = t
            .stage_catch_up_page(
                vec![server(12, 130, "a"), server(10, 125, "b")],
                Some(HistoryCursor::new("p2".into())),
                20,
            )
            .unwrap();
        assert_eq!(
            outcome,
            CatchUpOutcome::Continue(HistoryCursor::new("p2".into()))
        );
        // Page 2 contains old anchor 5 and an older message (seq 3) that must not
        // leak past the preserved older cursor.
        let outcome = t
            .stage_catch_up_page(
                vec![
                    server(7, 115, "c"),
                    server(5, 100, "old"),
                    server(3, 80, "older"),
                ],
                Some(HistoryCursor::new("p3".into())),
                20,
            )
            .unwrap();
        assert_eq!(outcome, CatchUpOutcome::Done);
        // A live event during catch-up must survive and dedupe against staged.
        let _ = t.insert_live(server(13, 140, "live"));
        let _ = t.insert_live(server(12, 130, "dup-live"));
        let added = t.finish_catch_up_merge();
        assert_eq!(
            added.iter().map(|m| m.seq.unwrap()).collect::<Vec<_>>(),
            vec![7, 10]
        );
        assert_eq!(
            t.snapshot()
                .messages
                .iter()
                .map(|m| m.seq.unwrap())
                .collect::<Vec<_>>(),
            vec![4, 5, 7, 10, 12, 13]
        );
        assert_eq!(t.older_cursor.as_ref().unwrap().as_str(), "oldest");
        assert!(!t.gap_warning);
        assert!(!t.catch_up_truncated);
        assert!(t.pending_anchors.is_none());
    }

    #[test]
    fn live_newer_than_anchors_does_not_stop_catch_up_early() {
        let mut t = Timeline::default();
        history_page(&mut t, &[(5, 100)], Some("old"));
        let anchors = t.anchor_seqs();
        t.start_catch_up(anchors);
        // A fresh live message arrives before the first catch-up page.
        let _ = t.insert_live(server(20, 200, "live"));
        // The newest page includes that live seq; it is not an old anchor.
        let outcome = t
            .stage_catch_up_page(
                vec![server(20, 200, "live"), server(15, 150, "missed")],
                Some(HistoryCursor::new("p2".into())),
                20,
            )
            .unwrap();
        assert_eq!(
            outcome,
            CatchUpOutcome::Continue(HistoryCursor::new("p2".into()))
        );
        let outcome = t
            .stage_catch_up_page(
                vec![server(10, 120, "missed2"), server(5, 100, "anchor")],
                None,
                20,
            )
            .unwrap();
        assert_eq!(outcome, CatchUpOutcome::Done);
        let _ = t.finish_catch_up_merge();
        assert_eq!(
            t.snapshot()
                .messages
                .iter()
                .map(|m| m.seq.unwrap())
                .collect::<Vec<_>>(),
            vec![5, 10, 15, 20]
        );
    }

    #[test]
    fn catch_up_budget_resets_to_latest_window_and_marks_truncated() {
        let mut t = Timeline::default();
        history_page(&mut t, &[(5, 100), (4, 90)], Some("old-cursor"));
        let anchors = t.anchor_seqs();
        t.start_catch_up(anchors);
        let _ = t.insert_live(server(40, 400, "live"));
        let outcome = t
            .stage_catch_up_page(
                vec![server(35, 350, "a"), server(30, 300, "b")],
                Some(HistoryCursor::new("next-page".into())),
                1,
            )
            .unwrap();
        assert_eq!(outcome, CatchUpOutcome::Truncated);
        let window = t.finish_catch_up_truncate();
        assert_eq!(
            window.iter().map(|m| m.seq.unwrap()).collect::<Vec<_>>(),
            vec![30, 35, 40]
        );
        assert_eq!(
            t.snapshot()
                .messages
                .iter()
                .map(|m| m.seq.unwrap())
                .collect::<Vec<_>>(),
            vec![30, 35, 40]
        );
        assert_eq!(t.older_cursor.as_ref().unwrap().as_str(), "next-page");
        assert!(t.catch_up_truncated);
        assert!(!t.gap_warning);
        // The dropped old messages are no longer present; loading older from the
        // new cursor can continue without a hidden gap.
        assert!(t.pending_anchors.is_none());
    }

    #[test]
    fn failed_catch_up_keeps_old_timeline_and_anchors_for_retry() {
        let mut t = Timeline::default();
        history_page(&mut t, &[(5, 100)], None);
        let anchors = t.anchor_seqs();
        t.start_catch_up(anchors);
        let _ = t.insert_live(server(9, 190, "live"));
        t.abort_catch_up(ChatError::Timeout);
        assert_eq!(t.snapshot().messages.len(), 2);
        assert!(t.gap_warning);
        assert_eq!(t.status, TimelineStatus::Error);
        assert_eq!(t.pending_anchors.as_ref().unwrap().len(), 1);
        // Retrying with the original anchor set still stops at seq 5, not seq 9.
        let anchors = t.pending_anchors.clone().unwrap();
        t.start_catch_up(anchors);
        let outcome = t
            .stage_catch_up_page(
                vec![server(9, 190, "live"), server(7, 170, "missed")],
                Some(HistoryCursor::new("p2".into())),
                20,
            )
            .unwrap();
        assert_eq!(
            outcome,
            CatchUpOutcome::Continue(HistoryCursor::new("p2".into()))
        );
        let outcome = t
            .stage_catch_up_page(vec![server(5, 100, "anchor")], None, 20)
            .unwrap();
        assert_eq!(outcome, CatchUpOutcome::Done);
        let _ = t.finish_catch_up_merge();
        assert_eq!(
            t.snapshot()
                .messages
                .iter()
                .map(|m| m.seq.unwrap())
                .collect::<Vec<_>>(),
            vec![5, 7, 9]
        );
    }

    #[test]
    fn legacy_live_messages_use_local_arrival_order() {
        let mut t = Timeline::default();
        let local = |text: &str| NewMessage {
            seq: None,
            created_at: None,
            uid: "u".into(),
            nickname: "n".into(),
            text: text.into(),
            channel: Some("lobby".into()),
            attachment: None,
        };
        let (k1, _, _) = t.insert_live(local("one"));
        let (k2, _, _) = t.insert_live(local("two"));
        assert_eq!(k1, MessageKey::Local(0));
        assert_eq!(k2, MessageKey::Local(1));
        assert_eq!(
            t.snapshot()
                .messages
                .iter()
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>(),
            vec!["one", "two"]
        );
        assert!(t.anchor_seqs().is_empty());
    }
}
