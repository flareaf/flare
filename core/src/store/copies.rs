//! Local facts behind the one-copy nudge: whether a real conversation
//! exists, on how many days the person wrote or read, whether an agent is
//! paired, and how often the nudge was dismissed. Counts and booleans
//! only; nothing here leaves the device (docs/guidelines/app.md F2, F6;
//! envelopes.md E1, E2).

use rusqlite::{Connection, OptionalExtension};

use super::{StoreError, sql_uint};

pub(crate) const MIGRATION: &str = "CREATE TABLE copies_nudge (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        dismissals INTEGER NOT NULL DEFAULT 0,
        dismissed_at INTEGER
    );
    INSERT INTO copies_nudge (id) VALUES (1);";

/// A person or group chat holding both a message of mine and one from
/// someone else; system rows, agent chats and client engagements do not
/// count (an engagement's own close is its signal).
pub(crate) fn mutual_reply(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM chats c
             WHERE c.kind IN ('person', 'group')
               AND NOT EXISTS (SELECT 1 FROM engagements e
                               WHERE e.mls_id = c.mls_group_id AND e.role = 'client')
               AND EXISTS (SELECT 1 FROM messages m
                           WHERE m.chat_id = c.id AND m.mine = 1 AND m.system IS NULL)
               AND EXISTS (SELECT 1 FROM messages m
                           WHERE m.chat_id = c.id AND m.mine = 0 AND m.system IS NULL))",
        )?
        .query_row([], |row| row.get(0))?)
}

/// Distinct UTC calendar days with a message in a person or group chat,
/// client engagements aside.
pub(crate) fn active_days(conn: &Connection) -> Result<u32, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT count(DISTINCT m.at / 86400000) FROM messages m
             JOIN chats c ON c.id = m.chat_id
             WHERE c.kind IN ('person', 'group') AND m.system IS NULL
               AND NOT EXISTS (SELECT 1 FROM engagements e
                               WHERE e.mls_id = c.mls_group_id AND e.role = 'client')",
        )?
        .query_row([], |row| row.get(0))?)
}

/// An agent in the local roster that is active and whose grant has not
/// expired by `now` (unix seconds), without contacting the cell.
pub(crate) fn agent_paired(conn: &Connection, now: u64) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM agents WHERE state = 'active' AND expires_at > ?1)",
        )?
        .query_row([sql_uint(now)?], |row| row.get(0))?)
}

/// How often the nudge was dismissed, and when last (unix milliseconds).
pub(crate) fn dismissals(conn: &Connection) -> Result<(u32, Option<u64>), StoreError> {
    let row: Option<(u32, Option<i64>)> = conn
        .prepare_cached("SELECT dismissals, dismissed_at FROM copies_nudge WHERE id = 1")?
        .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let (count, at) = row.ok_or(StoreError::Db)?;
    let at = at
        .map(u64::try_from)
        .transpose()
        .map_err(|_| StoreError::Db)?;
    Ok((count, at))
}

pub(crate) fn dismiss(conn: &Connection, at: u64) -> Result<(), StoreError> {
    let changed = conn
        .prepare_cached(
            "UPDATE copies_nudge SET dismissals = dismissals + 1, dismissed_at = ?1 WHERE id = 1",
        )?
        .execute([sql_uint(at)?])?;
    if changed == 1 {
        Ok(())
    } else {
        Err(StoreError::Db)
    }
}
