//! Local read receipts (ARCHITECTURE.md §1; docs/guidelines/envelopes.md E2).

use rusqlite::{Connection, OptionalExtension, params};

use super::{StoreError, read_uint};

pub(super) const MIGRATION: &str = "
    CREATE TABLE receipts (
        chat_id TEXT NOT NULL REFERENCES chats (id) ON DELETE CASCADE,
        reader BLOB NOT NULL CHECK (length(reader) = 32),
        read_rowid INTEGER NOT NULL,
        at INTEGER NOT NULL CHECK (at >= 0),
        PRIMARY KEY (chat_id, reader)
    ) STRICT, WITHOUT ROWID;";

/// Accept only a known user message ahead of this reader's prior watermark.
pub fn record(
    conn: &Connection,
    chat_id: &str,
    reader: &[u8; 32],
    message_id: &str,
    at: u64,
) -> Result<bool, StoreError> {
    let Ok(at) = i64::try_from(at) else {
        return Ok(false);
    };
    Ok(conn
        .prepare_cached(
            "INSERT INTO receipts (chat_id, reader, read_rowid, at)
             SELECT chat_id, ?2, rowid, ?4 FROM messages
             WHERE chat_id = ?1 AND id = ?3 AND system IS NULL
             ON CONFLICT (chat_id, reader) DO UPDATE SET
                 read_rowid = excluded.read_rowid, at = excluded.at
             WHERE excluded.read_rowid > receipts.read_rowid",
        )?
        .execute(params![chat_id, reader.as_slice(), message_id, at])?
        != 0)
}

/// Only other people currently in the group count toward its read position.
pub(crate) fn group_readers(
    conn: &Connection,
    chat_id: &str,
    me: &[u8; 32],
) -> Result<Vec<[u8; 32]>, StoreError> {
    let mut query = conn.prepare_cached(
        "SELECT identity FROM members
         WHERE chat_id = ?1 AND kind = 'person' AND left_at IS NULL AND identity != ?2",
    )?;
    let rows = query.query_map(params![chat_id, me.as_slice()], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The common read position of the supplied current readers, and the latest
/// timestamp of their watermarks. An empty roster or a missing reader has none.
pub fn read_through(
    conn: &Connection,
    chat_id: &str,
    people: &[[u8; 32]],
) -> Result<Option<(i64, u64)>, StoreError> {
    if people.is_empty() {
        return Ok(None);
    }
    let mut query = conn
        .prepare_cached("SELECT read_rowid, at FROM receipts WHERE chat_id = ?1 AND reader = ?2")?;
    let mut through = i64::MAX;
    let mut latest = 0;
    for reader in people {
        let Some((rowid, at)) = query
            .query_row(params![chat_id, reader.as_slice()], |row| {
                Ok((row.get::<_, i64>(0)?, read_uint(row, 1)?))
            })
            .optional()?
        else {
            return Ok(None);
        };
        through = through.min(rowid);
        latest = latest.max(at);
    }
    Ok(Some((through, latest)))
}
