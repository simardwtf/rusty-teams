//! View model of the SMS rail: plain data rebuilt from store reads and sync events.
//! No GPUI, no I/O besides the store reads passed in.

use std::collections::{HashMap, HashSet};

use phone_core::{DailyUsage, Direction, SmsPeer, SmsRules};
use phone_store::{
    ConversationId, ConversationRow, MessageId, MessageRow as StoreMessage, MessageStatus,
    PhoneStore, Result,
};

use super::sync::{Attention, SyncEvent, SyncState};

use chrono::{DateTime, Utc};

/// How a message is shown. Mapping from the stored status:
/// received → `Received`; sent → `Sent`; unknown → `NotConfirmed`; rejected → `Failed(reason)`;
/// sending → `Sending`; queued → `WillSendOnline` while polling is in backoff or needs
/// attention (the network is presumed down) or after a send handed the row back, else `Sending`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowStatus {
    Sending,
    Sent,
    NotConfirmed,
    Failed(String),
    WillSendOnline,
    Received,
}

#[derive(Clone, PartialEq, Eq)]
pub struct MessageRow {
    pub id: MessageId,
    pub direction: Direction,
    pub body: String,
    pub at: DateTime<Utc>,
    pub status: RowStatus,
    /// The stored status is `queued`; the display status follows the sync state.
    pub queued: bool,
}

impl std::fmt::Debug for MessageRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessageRow")
            .field("id", &self.id)
            .field("direction", &self.direction)
            .field("at", &self.at)
            .field("queued", &self.queued)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComposerState {
    /// Unicode scalar values typed.
    pub count: usize,
    pub max: usize,
    pub can_send: bool,
    pub over_limit: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BannerAction {
    Retry,
}

/// One banner at most. A `NeedsAttention` state wins over the daily-usage notice, which is a
/// lower-priority banner of its own (warn at 80 %, exhausted at the limit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Banner {
    NotAllowedIp { seen_ip: Option<String> },
    BadCredentials,
    DailyWarn,
    DailyExhausted,
}

impl Banner {
    pub fn action(&self) -> Option<BannerAction> {
        matches!(self, Self::NotAllowedIp { .. }).then_some(BannerAction::Retry)
    }
}

pub struct PhoneModel {
    account: String,
    rules: SmsRules,
    conversations: Vec<ConversationRow>,
    threads: HashMap<ConversationId, Vec<MessageRow>>,
    sync: SyncState,
    usage: DailyUsage,
    /// Queued rows handed back by a failed send.
    returned: HashSet<MessageId>,
}

impl PhoneModel {
    pub fn new(account: impl Into<String>, rules: SmsRules) -> Self {
        Self {
            account: account.into(),
            rules,
            conversations: Vec::new(),
            threads: HashMap::new(),
            sync: SyncState::Idle,
            usage: DailyUsage::Ok,
            returned: HashSet::new(),
        }
    }

    /// Re-reads the conversation list and every thread loaded so far.
    pub fn reload(&mut self, store: &PhoneStore) -> Result<()> {
        self.conversations = store.list_conversations(&self.account)?;
        let loaded: Vec<ConversationId> = self.threads.keys().copied().collect();
        for conv in loaded {
            self.load_thread(store, conv)?;
        }
        Ok(())
    }

    pub fn load_thread(&mut self, store: &PhoneStore, conv: ConversationId) -> Result<()> {
        let rows = store.list_messages(conv)?;
        for row in &rows {
            if row.status != MessageStatus::Queued {
                self.returned.remove(&row.id);
            }
        }
        let mut view: Vec<MessageRow> = rows.iter().map(|m| self.view_row(m)).collect();
        view.sort_by_key(|m| (m.at, m.id.0));
        self.threads.insert(conv, view);
        Ok(())
    }

    /// Marks `conv` read in the store and in the model.
    pub fn open_conversation(&mut self, store: &PhoneStore, conv: ConversationId) -> Result<()> {
        store.mark_read(conv)?;
        self.load_thread(store, conv)?;
        self.conversations = store.list_conversations(&self.account)?;
        Ok(())
    }

    pub fn apply_event(&mut self, store: &PhoneStore, event: &SyncEvent) -> Result<()> {
        match event {
            SyncEvent::Received { .. } | SyncEvent::MessageChanged(_) => self.reload(store),
            SyncEvent::DailyUsage(u) => {
                self.usage = *u;
                Ok(())
            }
        }
    }

    pub fn set_sync_state(&mut self, state: SyncState) {
        if state == SyncState::Idle {
            self.returned.clear();
        }
        self.sync = state;
        self.refresh_queued();
    }

    /// A send handed this row back (the request never left): show it as waiting for the network.
    pub fn send_returned(&mut self, id: MessageId) {
        self.returned.insert(id);
        self.returned.insert(id);
        self.returned.insert(id);
        self.refresh_queued();
    }

    pub fn conversations(&self) -> &[ConversationRow] {
        &self.conversations
    }

    /// Messages of a loaded thread, oldest first; empty before [`PhoneModel::load_thread`].
    pub fn thread(&self, conv: ConversationId) -> &[MessageRow] {
        self.threads.get(&conv).map_or(&[], Vec::as_slice)
    }

    pub fn total_unread(&self) -> u32 {
        self.conversations.iter().map(|c| c.unread).sum()
    }

    pub fn composer(&self, text: &str) -> ComposerState {
        let count = text.chars().count();
        let over_limit = count > self.rules.max_chars;
        ComposerState {
            count,
            max: self.rules.max_chars,
            can_send: self.rules.check(text).is_ok() && self.usage != DailyUsage::Exhausted,
            over_limit,
        }
    }

    pub fn banner(&self) -> Option<Banner> {
        match &self.sync {
            SyncState::NeedsAttention(Attention::NotAllowedIp { seen_ip }) => {
                Some(Banner::NotAllowedIp {
                    seen_ip: seen_ip.clone(),
                })
            }
            SyncState::NeedsAttention(Attention::BadCredentials) => Some(Banner::BadCredentials),
            _ => match self.usage {
                DailyUsage::Ok => None,
                DailyUsage::Warn => Some(Banner::DailyWarn),
                DailyUsage::Exhausted => Some(Banner::DailyExhausted),
            },
        }
    }

    fn offline(&self) -> bool {
        matches!(
            self.sync,
            SyncState::Backoff { .. } | SyncState::NeedsAttention(_)
        )
    }

    fn view_row(&self, m: &StoreMessage) -> MessageRow {
        let status = match m.status {
            MessageStatus::Received => RowStatus::Received,
            MessageStatus::Sent => RowStatus::Sent,
            MessageStatus::Unknown => RowStatus::NotConfirmed,
            MessageStatus::Rejected => {
                RowStatus::Failed(m.reject_reason.clone().unwrap_or_default())
            }
            MessageStatus::Sending => RowStatus::Sending,
            MessageStatus::Queued => self.queued_status(m.id),
        };
        MessageRow {
            id: m.id,
            direction: m.direction,
            body: m.body.clone(),
            at: m.sent_at.unwrap_or(m.created_at),
            status,
            queued: m.status == MessageStatus::Queued,
        }
    }

    fn queued_status(&self, id: MessageId) -> RowStatus {
        if self.offline() || self.returned.contains(&id) {
            RowStatus::WillSendOnline
        } else {
            RowStatus::Sending
        }
    }

    fn refresh_queued(&mut self) {
        let offline = self.offline();
        let returned = &self.returned;
        for row in self.threads.values_mut().flatten().filter(|r| r.queued) {
            row.status = if offline || returned.contains(&row.id) {
                RowStatus::WillSendOnline
            } else {
                RowStatus::Sending
            };
        }
    }
}

/// List title: the contact name when set, else the number or sender id.
pub fn conversation_title(c: &ConversationRow) -> String {
    match &c.alias {
        Some(a) if !a.trim().is_empty() => a.clone(),
        _ => match &c.peer {
            SmsPeer::Number(n) => n.as_e164().to_owned(),
            SmsPeer::Other(s) => s.clone(),
        },
    }
}
