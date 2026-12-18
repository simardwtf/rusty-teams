use chrono::{DateTime, Utc};
use phone_core::{PhoneNumber, ProviderNumber, SmsPeer};
use rusqlite::{OptionalExtension, Transaction, params};

use crate::error::Result;
use crate::store::{PhoneStore, parse_number, parse_peer, parse_ts, ts};

/// Account id used for conversations whose own number is not registered in `phone_numbers`.
pub const DEFAULT_ACCOUNT: &str = "default";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConversationId(pub i64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationRow {
    pub id: ConversationId,
    pub account_id: String,
    pub own: PhoneNumber,
    pub peer: SmsPeer,
    pub last_message_at: DateTime<Utc>,
    pub unread: u32,
    /// Contact name set with `set_alias`, if any.
    pub alias: Option<String>,
    /// Body of the newest message, for list previews.
    pub last_body: Option<String>,
}

const SELECT: &str =
    "SELECT c.id, c.account_id, c.own_e164, c.peer_e164, c.last_message_at, c.unread,
        (SELECT display_name FROM phone_contacts WHERE peer_e164 = c.peer_e164),
        (SELECT body FROM phone_messages WHERE conversation_id = c.id
            ORDER BY created_at DESC, id DESC LIMIT 1)
     FROM phone_conversations c";

type Raw = (
    i64,
    String,
    String,
    String,
    String,
    u32,
    Option<String>,
    Option<String>,
);

fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Raw> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
    ))
}

fn build(
    (id, account_id, own, peer, last, unread, alias, last_body): Raw,
) -> Result<ConversationRow> {
    Ok(ConversationRow {
        id: ConversationId(id),
        account_id,
        own: parse_number(&own)?,
        peer: parse_peer(&peer)?,
        last_message_at: parse_ts(&last)?,
        unread,
        alias,
        last_body,
    })
}

/// Finds or creates the conversation; `at` seeds `last_message_at` for a new row.
pub(crate) fn ensure_tx(
    tx: &Transaction<'_>,
    account: &str,
    own: &PhoneNumber,
    peer: &SmsPeer,
    at: DateTime<Utc>,
) -> rusqlite::Result<ConversationId> {
    tx.execute(
        "INSERT OR IGNORE INTO phone_conversations (account_id, own_e164, peer_e164, last_message_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![account, own.as_e164(), peer.key(), ts(at)],
    )?;
    tx.query_row(
        "SELECT id FROM phone_conversations WHERE account_id = ?1 AND own_e164 = ?2 AND peer_e164 = ?3",
        params![account, own.as_e164(), peer.key()],
        |r| r.get(0).map(ConversationId),
    )
}

impl PhoneStore {
    pub fn api_user(&self, account: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT api_user FROM phone_accounts WHERE id = ?1",
                [account],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn ensure_conversation(
        &self,
        account: &str,
        own: &PhoneNumber,
        peer: &PhoneNumber,
    ) -> Result<ConversationId> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let id = ensure_tx(
            &tx,
            account,
            own,
            &SmsPeer::Number(peer.clone()),
            Utc::now(),
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn conversation(&self, id: ConversationId) -> Result<Option<ConversationRow>> {
        let row = self
            .conn()
            .query_row(&format!("{SELECT} WHERE c.id = ?1"), [id.0], read)
            .optional()?;
        row.map(build).transpose()
    }

    /// Conversations of `account`, newest message first.
    pub fn list_conversations(&self, account: &str) -> Result<Vec<ConversationRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "{SELECT} WHERE c.account_id = ?1 ORDER BY c.last_message_at DESC, c.id DESC"
        ))?;
        let rows = stmt
            .query_map([account], read)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(build).collect()
    }

    pub fn mark_read(&self, conv: ConversationId) -> Result<()> {
        self.conn().execute(
            "UPDATE phone_conversations SET unread = 0 WHERE id = ?1",
            [conv.0],
        )?;
        Ok(())
    }

    /// Sets the display name for `peer` (all accounts); an empty name removes it.
    pub fn set_alias(&self, peer: &SmsPeer, name: &str) -> Result<()> {
        let conn = self.conn();
        let name = name.trim();
        if name.is_empty() {
            conn.execute(
                "DELETE FROM phone_contacts WHERE peer_e164 = ?1",
                [peer.key()],
            )?;
        } else {
            conn.execute(
                "INSERT INTO phone_contacts (peer_e164, display_name) VALUES (?1, ?2)
                 ON CONFLICT(peer_e164) DO UPDATE SET display_name = excluded.display_name",
                params![peer.key(), name],
            )?;
        }
        Ok(())
    }

    pub fn upsert_account(
        &self,
        id: &str,
        provider: &str,
        label: &str,
        api_user: &str,
        created_at: DateTime<Utc>,
    ) -> Result<()> {
        self.conn().execute(
            "INSERT INTO phone_accounts (id, provider, label, api_user, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET provider = excluded.provider,
                label = excluded.label, api_user = excluded.api_user",
            params![id, provider, label, api_user, ts(created_at)],
        )?;
        Ok(())
    }

    /// Replaces the number list of an existing account.
    pub fn replace_numbers(&self, account: &str, numbers: &[ProviderNumber]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM phone_numbers WHERE account_id = ?1", [account])?;
        for n in numbers {
            tx.execute(
                "INSERT OR REPLACE INTO phone_numbers
                    (account_id, e164, provider_ref, sms_enabled, sip_username)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    account,
                    n.e164.as_e164(),
                    n.provider_ref,
                    n.sms_enabled,
                    n.sip_username
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn numbers(&self, account: &str) -> Result<Vec<ProviderNumber>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT e164, provider_ref, sms_enabled, sip_username FROM phone_numbers
             WHERE account_id = ?1 ORDER BY e164",
        )?;
        let rows = stmt
            .query_map([account], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(e164, provider_ref, sms_enabled, sip_username)| {
                Ok(ProviderNumber {
                    e164: parse_number(&e164)?,
                    provider_ref,
                    sms_enabled,
                    sip_username,
                })
            })
            .collect()
    }
}
