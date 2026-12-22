use chrono::{DateTime, Utc};
use phone_core::{PhoneNumber, SmsPeer};
use rusqlite::params;

use crate::error::{Error, Result};
use crate::store::{PhoneStore, parse_number, parse_ts, ts};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CallId(pub i64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallDirection {
    Incoming,
    Outgoing,
}

impl CallDirection {
    fn as_str(self) -> &'static str {
        match self {
            Self::Incoming => "incoming",
            Self::Outgoing => "outgoing",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallResult {
    Answered,
    Missed,
    Declined,
    Failed,
}

impl CallResult {
    fn as_str(self) -> &'static str {
        match self {
            Self::Answered => "answered",
            Self::Missed => "missed",
            Self::Declined => "declined",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallRow {
    pub id: CallId,
    pub account_id: String,
    pub own: PhoneNumber,
    pub peer: SmsPeer,
    pub direction: CallDirection,
    pub started_at: DateTime<Utc>,
    /// `None` while the call has not finished.
    pub duration_s: Option<u32>,
    pub result: Option<CallResult>,
}

impl PhoneStore {
    pub fn insert_call(
        &self,
        account: &str,
        own: &PhoneNumber,
        peer: &SmsPeer,
        direction: CallDirection,
        started_at: DateTime<Utc>,
    ) -> Result<CallId> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO phone_calls (account_id, own_e164, peer_e164, direction, started_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                account,
                own.as_e164(),
                peer.key(),
                direction.as_str(),
                ts(started_at)
            ],
        )?;
        Ok(CallId(conn.last_insert_rowid()))
    }

    /// Records the end of a call; false when the id is unknown.
    pub fn finish_call(&self, id: CallId, duration_s: u32, result: CallResult) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE phone_calls SET duration_s = ?2, result = ?3 WHERE id = ?1",
            params![id.0, duration_s, result.as_str()],
        )? == 1)
    }

    /// Newest calls first.
    pub fn recent_calls(&self, limit: u32) -> Result<Vec<CallRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, account_id, own_e164, peer_e164, direction, started_at, duration_s, result
             FROM phone_calls ORDER BY started_at DESC, id DESC LIMIT ?1",
        )?;
        let rows = stmt
            .query_map([limit], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<u32>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(
                |(id, account_id, own, peer, dir, started, duration_s, result)| {
                    Ok(CallRow {
                        id: CallId(id),
                        account_id,
                        own: parse_number(&own)?,
                        peer: SmsPeer::from_key(&peer)
                            .ok_or_else(|| Error::Corrupt("call peer".into()))?,
                        direction: match dir.as_str() {
                            "incoming" => CallDirection::Incoming,
                            "outgoing" => CallDirection::Outgoing,
                            _ => return Err(Error::Corrupt("call direction".into())),
                        },
                        started_at: parse_ts(&started)?,
                        duration_s,
                        result: match result.as_deref() {
                            None => None,
                            Some("answered") => Some(CallResult::Answered),
                            Some("missed") => Some(CallResult::Missed),
                            Some("declined") => Some(CallResult::Declined),
                            Some("failed") => Some(CallResult::Failed),
                            Some(_) => return Err(Error::Corrupt("call result".into())),
                        },
                    })
                },
            )
            .collect()
    }
}
