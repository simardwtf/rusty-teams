use rusqlite::{Connection, Transaction};

use crate::error::{Error, Result};

/// One schema step. Runs in its own transaction; `user_version` becomes its 1-based index.
pub struct Migration {
    pub script: &'static str,
    pub after: Option<fn(&Transaction<'_>) -> Result<()>>,
}

const MIGRATIONS: &[Migration] = &[Migration {
    script: include_str!("migrations/0001_initial.sql"),
    after: None,
}];

pub fn latest_version() -> i64 {
    MIGRATIONS.len() as i64
}

pub fn migrate(connection: &mut Connection) -> Result<()> {
    apply(connection, MIGRATIONS)
}

/// Runs `list` on `connection`; exposed so tests can inject a broken step.
#[doc(hidden)]
pub fn apply(connection: &mut Connection, list: &[Migration]) -> Result<()> {
    let found: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let supported = list.len() as i64;
    if found > supported {
        return Err(Error::SchemaTooNew { found, supported });
    }
    for (index, migration) in list.iter().enumerate().skip(found as usize) {
        let transaction = connection.transaction()?;
        transaction.execute_batch(migration.script)?;
        if let Some(after) = migration.after {
            after(&transaction)?;
        }
        transaction.pragma_update(None, "user_version", index as i64 + 1)?;
        transaction.commit()?;
    }
    Ok(())
}
