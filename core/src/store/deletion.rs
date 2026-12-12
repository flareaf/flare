//! The last signed operation is bound to this installation's exact device
//! before it leaves (roadmap decision 38; docs/guidelines/envelopes.md E2).

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::{StoreError, sql_uint};

pub(crate) const MIGRATION: &str = "
    CREATE TABLE account_deletion (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        started_at INTEGER NOT NULL,
        device_id TEXT NOT NULL,
        self_removal_sent INTEGER NOT NULL DEFAULT 0 CHECK (self_removal_sent IN (0, 1)),
        confirmed INTEGER NOT NULL DEFAULT 0 CHECK (confirmed = 0 OR self_removal_sent = 1)
    );";

pub(crate) struct Deletion {
    pub device_id: String,
    pub confirmed: bool,
}

pub(crate) fn start(tx: &Transaction<'_>, now: u64, device_id: &str) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO account_deletion (id, started_at, device_id) VALUES (1, ?1, ?2)",
        params![sql_uint(now)?, device_id],
    )?;
    Ok(())
}

pub(crate) fn mark_self_sent(tx: &Transaction<'_>, device_id: &str) -> Result<(), StoreError> {
    if tx.execute(
        "UPDATE account_deletion SET self_removal_sent = 1 WHERE id = 1 AND device_id = ?1",
        [device_id],
    )? != 1
    {
        return Err(StoreError::Db);
    }
    Ok(())
}

pub(crate) fn confirm(tx: &Transaction<'_>, device_id: &str) -> Result<(), StoreError> {
    if tx.execute(
        "UPDATE account_deletion SET confirmed = 1
         WHERE id = 1 AND device_id = ?1 AND self_removal_sent = 1",
        [device_id],
    )? != 1
    {
        return Err(StoreError::Db);
    }
    Ok(())
}

pub(crate) fn state(conn: &Connection) -> Result<Option<Deletion>, StoreError> {
    let state: Option<(String, bool, bool)> = conn
        .query_row(
            "SELECT device_id, self_removal_sent, confirmed FROM account_deletion WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    match state {
        None => Ok(None),
        Some((device_id, true, confirmed)) => Ok(Some(Deletion {
            device_id,
            confirmed,
        })),
        // `start` and `mark_self_sent` always commit together. Fail closed.
        Some(_) => Err(StoreError::Db),
    }
}
