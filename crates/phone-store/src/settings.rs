use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};

use crate::error::Result;
use crate::store::{PhoneStore, parse_ts, ts};

fn last_seen_key(account: &str) -> String {
    format!("last_seen.{account}")
}

impl PhoneStore {
    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT value FROM phone_settings WHERE key = ?1",
                [key],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO phone_settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Newest provider message time already polled for `account`.
    pub fn last_seen(&self, account: &str) -> Result<Option<DateTime<Utc>>> {
        self.get_setting(&last_seen_key(account))?
            .map(|s| parse_ts(&s))
            .transpose()
    }

    pub fn set_last_seen(&self, account: &str, t: DateTime<Utc>) -> Result<()> {
        self.set_setting(&last_seen_key(account), &ts(t))
    }
}
