//! Requests to connect, as received, and the ones this account sent
//! (ARCHITECTURE.md D4; docs/guidelines/delivery.md D10): the newest 100
//! kept, nothing a stranger wrote.

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use super::{StoreError, read_uint, sql_uint};
use crate::outcome::RequestSummary;

pub(super) const MIGRATION: &str = "CREATE TABLE requests (
    seq INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    identity BLOB NOT NULL UNIQUE CHECK (length(identity) = 32),
    handle TEXT NOT NULL,
    token TEXT NOT NULL,
    at INTEGER NOT NULL CHECK (at >= 0)
) STRICT;
CREATE TABLE handle_asks (
    identity BLOB PRIMARY KEY CHECK (length(identity) = 32),
    handle TEXT NOT NULL,
    selector TEXT NOT NULL,
    at INTEGER NOT NULL CHECK (at >= 0)
) STRICT;";

const MAX_REQUESTS: i64 = 100;
pub(crate) const ASK_LIFETIME: u64 = 30 * 86_400;

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) struct RequestRow {
    pub id: String,
    pub identity: [u8; 32],
    pub handle: String,
    pub token: String,
    pub at: u64,
}

/// Replacements advance the arrival order, but replayed content keeps its
/// original id, age and position. The mailbox cursor commits with this write.
pub(crate) fn put(conn: &Transaction<'_>, new: &RequestRow) -> Result<bool, StoreError> {
    let changed = conn.execute(
        "INSERT INTO requests (seq, id, identity, handle, token, at)
         VALUES ((SELECT coalesce(max(seq), 0) + 1 FROM requests), ?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(identity) DO UPDATE SET seq = excluded.seq, id = excluded.id,
             handle = excluded.handle, token = excluded.token, at = excluded.at
         WHERE requests.handle <> excluded.handle OR requests.token <> excluded.token",
        params![
            new.id,
            new.identity.as_slice(),
            new.handle,
            new.token,
            sql_uint(new.at)?,
        ],
    )? != 0;
    if changed {
        conn.execute(
            "DELETE FROM requests WHERE seq < (
                SELECT seq FROM requests ORDER BY seq DESC LIMIT 1 OFFSET ?1
             )",
            [MAX_REQUESTS - 1],
        )?;
    }
    Ok(changed)
}

fn row(row: &Row<'_>) -> rusqlite::Result<RequestRow> {
    Ok(RequestRow {
        id: row.get(0)?,
        identity: row.get(1)?,
        handle: row.get(2)?,
        token: row.get(3)?,
        at: read_uint(row, 4)?,
    })
}

pub(crate) fn list(conn: &Connection) -> Result<Vec<RequestSummary>, StoreError> {
    let mut statement =
        conn.prepare_cached("SELECT id, handle, at FROM requests ORDER BY seq DESC")?;
    let rows = statement.query_map([], |row| {
        Ok(RequestSummary {
            id: row.get(0)?,
            handle: row.get(1)?,
            at: read_uint(row, 2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn get(conn: &Connection, id: &str) -> Result<Option<RequestRow>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT id, identity, handle, token, at FROM requests WHERE id = ?1",
            [id],
            row,
        )
        .optional()?)
}

pub(crate) fn delete(conn: &Connection, id: &str) -> Result<bool, StoreError> {
    Ok(conn.execute("DELETE FROM requests WHERE id = ?1", [id])? != 0)
}

pub(crate) fn delete_by_identity(
    conn: &Connection,
    identity: &[u8; 32],
) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "DELETE FROM requests WHERE identity = ?1",
        [identity.as_slice()],
    )? != 0)
}

pub(crate) fn ask_put(
    conn: &Connection,
    identity: &[u8; 32],
    handle: &str,
    selector: &str,
    at: u64,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO handle_asks (identity, handle, selector, at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(identity) DO UPDATE SET handle = excluded.handle,
             selector = excluded.selector, at = excluded.at",
        params![identity.as_slice(), handle, selector, sql_uint(at)?],
    )?;
    Ok(())
}

/// Consume the hint only once the caller has authenticated a fresh 1:1 Welcome.
pub(crate) fn ask_take(
    conn: &Connection,
    identity: &[u8; 32],
) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "DELETE FROM handle_asks WHERE identity = ?1 RETURNING handle",
            [identity.as_slice()],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn asks_expire(conn: &Connection, now: u64) -> Result<(), StoreError> {
    if let Some(cutoff) = now.checked_sub(ASK_LIFETIME) {
        conn.execute(
            "DELETE FROM handle_asks WHERE at <= ?1",
            [sql_uint(cutoff)?],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
