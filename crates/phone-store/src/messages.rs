use chrono::{DateTime, Utc};
use phone_core::{Direction, PhoneNumber, ProviderSms};
use rusqlite::{OptionalExtension, params};

use crate::conversations::{ConversationId, DEFAULT_ACCOUNT, ensure_tx};
use crate::error::{Error, Result};
use crate::store::{PhoneStore, parse_number, parse_ts, ts};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MessageId(pub i64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageStatus {
    Queued,
    Sending,
    Sent,
    Rejected,
    /// Ambiguous send; never resent automatically.
    Unknown,
    Received,
}

impl MessageStatus {
    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "queued" => Self::Queued,
            "sending" => Self::Sending,
            "sent" => Self::Sent,
            "rejected" => Self::Rejected,
            "unknown" => Self::Unknown,
            "received" => Self::Received,
            _ => return Err(Error::Corrupt("message status".into())),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Upsert {
    /// A new row was stored.
    Inserted,
    /// Nothing new: the provider id was known, or the message confirmed an unconfirmed
    /// local send (`sending`/`unknown` row with the same text), which now carries its id.
    Duplicate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageRow {
    pub id: MessageId,
    pub conversation_id: ConversationId,
    pub direction: Direction,
    pub body: String,
    pub provider_id: Option<String>,
    pub status: MessageStatus,
    pub reject_reason: Option<String>,
    pub sent_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// A local outgoing message with the data needed to send or reconcile it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingRow {
    pub id: MessageId,
    pub conversation_id: ConversationId,
    pub account_id: String,
    pub own: PhoneNumber,
    pub peer: PhoneNumber,
    pub body: String,
    pub created_at: DateTime<Utc>,
}

const MESSAGE_COLS: &str = "id, conversation_id, direction, body, provider_id, status,
    reject_reason, sent_at, created_at";

type RawMessage = (
    i64,
    i64,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    String,
);

fn raw(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawMessage> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
    ))
}

fn build(
    (id, conv, dir, body, provider_id, status, reject_reason, sent_at, created_at): RawMessage,
) -> Result<MessageRow> {
    Ok(MessageRow {
        id: MessageId(id),
        conversation_id: ConversationId(conv),
        direction: match dir.as_str() {
            "incoming" => Direction::Incoming,
            "outgoing" => Direction::Outgoing,
            _ => return Err(Error::Corrupt("message direction".into())),
        },
        body,
        provider_id,
        status: MessageStatus::parse(&status)?,
        reject_reason,
        sent_at: sent_at.as_deref().map(parse_ts).transpose()?,
        created_at: parse_ts(&created_at)?,
    })
}

const OUTGOING_SELECT: &str = "SELECT m.id, m.conversation_id, c.account_id, c.own_e164,
        c.peer_e164, m.body, m.created_at
     FROM phone_messages m JOIN phone_conversations c ON c.id = m.conversation_id";

fn outgoing_rows(store: &PhoneStore, filter: &str) -> Result<Vec<OutgoingRow>> {
    let conn = store.conn();
    let mut stmt = conn.prepare(&format!("{OUTGOING_SELECT} {filter}"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(id, conv, account_id, own, peer, body, created)| {
            Ok(OutgoingRow {
                id: MessageId(id),
                conversation_id: ConversationId(conv),
                account_id,
                own: parse_number(&own)?,
                peer: parse_number(&peer)?,
                body,
                created_at: parse_ts(&created)?,
            })
        })
        .collect()
}

impl PhoneStore {
    /// Stores a new outgoing message as `queued`.
    pub fn insert_outgoing(&self, conv: ConversationId, body: &str) -> Result<MessageId> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let now = ts(Utc::now());
        tx.execute(
            "INSERT INTO phone_messages (conversation_id, direction, body, status, created_at)
             VALUES (?1, 'outgoing', ?2, 'queued', ?3)",
            params![conv.0, body, now],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "UPDATE phone_conversations SET last_message_at = MAX(last_message_at, ?2) WHERE id = ?1",
            params![conv.0, now],
        )?;
        tx.commit()?;
        Ok(MessageId(id))
    }

    /// Compare-and-set `queued` → `sending`. True only for the caller that changed the row.
    /// Stamps `sent_at` with the claim time (the moment the request may leave).
    pub fn claim_for_send(&self, id: MessageId) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE phone_messages SET status = 'sending', sent_at = ?2
             WHERE id = ?1 AND status = 'queued'",
            params![id.0, ts(Utc::now())],
        )? == 1)
    }

    /// `sending` → `sent` with the provider id. A row already confirmed by polling
    /// with the same id is left as is. False when nothing changed.
    pub fn mark_sent(&self, id: MessageId, provider_id: &str) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE phone_messages SET status = 'sent', provider_id = ?2, reject_reason = NULL
             WHERE id = ?1 AND status IN ('sending', 'unknown')",
            params![id.0, provider_id],
        )? == 1)
    }

    pub fn mark_rejected(&self, id: MessageId, reason: &str) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE phone_messages SET status = 'rejected', reject_reason = ?2
             WHERE id = ?1 AND status = 'sending'",
            params![id.0, reason],
        )? == 1)
    }

    pub fn mark_unknown(&self, id: MessageId) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE phone_messages SET status = 'unknown' WHERE id = ?1 AND status = 'sending'",
            [id.0],
        )? == 1)
    }

    /// `rejected` or `unknown` → `queued` for a user-requested retry. The caller must have
    /// the user's confirmation for `unknown` rows (the first send may have gone out).
    pub fn requeue(&self, id: MessageId) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE phone_messages SET status = 'queued', reject_reason = NULL, sent_at = NULL
             WHERE id = ?1 AND status IN ('rejected', 'unknown')",
            [id.0],
        )? == 1)
    }

    /// Startup recovery: a crash mid-send leaves `sending` rows; they become `unknown`.
    pub fn sending_to_unknown_on_start(&self) -> Result<usize> {
        Ok(self.conn().execute(
            "UPDATE phone_messages SET status = 'unknown' WHERE status = 'sending'",
            [],
        )?)
    }

    /// Outgoing rows waiting to be sent, oldest first.
    pub fn queued(&self) -> Result<Vec<OutgoingRow>> {
        outgoing_rows(
            self,
            "WHERE m.status = 'queued' ORDER BY m.created_at, m.id",
        )
    }

    /// Outgoing rows whose delivery is unconfirmed, oldest first.
    pub fn unknown_candidates(&self) -> Result<Vec<OutgoingRow>> {
        outgoing_rows(
            self,
            "WHERE m.status = 'unknown' ORDER BY m.created_at, m.id",
        )
    }

    /// Confirms an `unknown` row as sent with the provider's id. If a row with that
    /// provider id already exists (polling stored it first) the unconfirmed duplicate is
    /// removed instead. False when the row was no longer `unknown`.
    pub fn reconcile(&self, id: MessageId, provider_id: &str) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let taken: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM phone_messages WHERE provider_id = ?1 AND id <> ?2)",
            params![provider_id, id.0],
            |r| r.get(0),
        )?;
        let changed = if taken {
            tx.execute(
                "DELETE FROM phone_messages WHERE id = ?1 AND status = 'unknown'",
                [id.0],
            )?
        } else {
            tx.execute(
                "UPDATE phone_messages SET status = 'sent', provider_id = ?2
                 WHERE id = ?1 AND status = 'unknown'",
                params![id.0, provider_id],
            )?
        };
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Outgoing messages that count toward the daily limit since `t`:
    /// `sending`, `sent` and `unknown`, by claim/send time.
    pub fn sent_since(&self, t: DateTime<Utc>) -> Result<u32> {
        Ok(self.conn().query_row(
            "SELECT COUNT(*) FROM phone_messages
             WHERE direction = 'outgoing' AND status IN ('sending', 'sent', 'unknown')
               AND COALESCE(sent_at, created_at) >= ?1",
            [ts(t)],
            |r| r.get(0),
        )?)
    }

    /// Stores a provider message under the account owning its own number (or
    /// [`DEFAULT_ACCOUNT`]). See [`PhoneStore::upsert_provider_for`].
    pub fn upsert_provider(&self, sms: &ProviderSms) -> Result<Upsert> {
        let account: Option<String> = self
            .conn()
            .query_row(
                "SELECT account_id FROM phone_numbers WHERE e164 = ?1 ORDER BY account_id LIMIT 1",
                [sms.own.as_e164()],
                |r| r.get(0),
            )
            .optional()?;
        self.upsert_provider_for(account.as_deref().unwrap_or(DEFAULT_ACCOUNT), sms)
    }

    /// Dedups by provider id. Incoming messages are inserted as `received` and bump the
    /// conversation's unread count. Outgoing ones confirm the oldest local `sending` or
    /// `unknown` row with the same text (no resend, no second row); with no such row
    /// (sent from the provider portal) they are inserted as `sent`.
    pub fn upsert_provider_for(&self, account: &str, sms: &ProviderSms) -> Result<Upsert> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let known: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM phone_messages WHERE provider_id = ?1)",
            [&sms.provider_id],
            |r| r.get(0),
        )?;
        if known {
            return Ok(Upsert::Duplicate);
        }
        let at = ts(sms.at);
        let conv = ensure_tx(&tx, account, &sms.own, &sms.peer, sms.at)?;
        let result = match sms.direction {
            Direction::Incoming => {
                tx.execute(
                    "INSERT INTO phone_messages
                        (conversation_id, direction, body, provider_id, status, sent_at, created_at)
                     VALUES (?1, 'incoming', ?2, ?3, 'received', ?4, ?4)",
                    params![conv.0, sms.body, sms.provider_id, at],
                )?;
                tx.execute(
                    "UPDATE phone_conversations SET unread = unread + 1,
                        last_message_at = MAX(last_message_at, ?2) WHERE id = ?1",
                    params![conv.0, at],
                )?;
                Upsert::Inserted
            }
            Direction::Outgoing => {
                let local: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM phone_messages
                         WHERE conversation_id = ?1 AND direction = 'outgoing'
                           AND provider_id IS NULL AND status IN ('sending', 'unknown')
                           AND body = ?2
                         ORDER BY created_at, id LIMIT 1",
                        params![conv.0, sms.body],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(local) = local {
                    tx.execute(
                        "UPDATE phone_messages SET status = 'sent', provider_id = ?2
                         WHERE id = ?1",
                        params![local, sms.provider_id],
                    )?;
                    Upsert::Duplicate
                } else {
                    tx.execute(
                        "INSERT INTO phone_messages
                            (conversation_id, direction, body, provider_id, status, sent_at, created_at)
                         VALUES (?1, 'outgoing', ?2, ?3, 'sent', ?4, ?4)",
                        params![conv.0, sms.body, sms.provider_id, at],
                    )?;
                    tx.execute(
                        "UPDATE phone_conversations SET last_message_at = MAX(last_message_at, ?2)
                         WHERE id = ?1",
                        params![conv.0, at],
                    )?;
                    Upsert::Inserted
                }
            }
        };
        tx.commit()?;
        Ok(result)
    }

    pub fn message(&self, id: MessageId) -> Result<Option<MessageRow>> {
        let row = self
            .conn()
            .query_row(
                &format!("SELECT {MESSAGE_COLS} FROM phone_messages WHERE id = ?1"),
                [id.0],
                raw,
            )
            .optional()?;
        row.map(build).transpose()
    }

    /// Messages of a conversation, oldest first.
    pub fn list_messages(&self, conv: ConversationId) -> Result<Vec<MessageRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {MESSAGE_COLS} FROM phone_messages WHERE conversation_id = ?1
             ORDER BY created_at, id"
        ))?;
        let rows = stmt
            .query_map([conv.0], raw)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(build).collect()
    }
}
