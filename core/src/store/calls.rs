//! Authenticated offers and short, SDP-free dispositions in SQLCipher
//! (docs/guidelines/envelopes.md E2, E4; delivery.md D2; wireframe 2.6).

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::{StoreError, read_uint, sql_uint};

pub(super) const MIGRATION: &str = "
    CREATE TABLE pending_calls (
        chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
        call_id TEXT NOT NULL,
        subject BLOB NOT NULL CHECK(length(subject) = 32),
        offer TEXT NOT NULL,
        video INTEGER NOT NULL,
        sent_at INTEGER NOT NULL,
        ring_until INTEGER NOT NULL,
        presented INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY(chat_id, call_id)
    ) WITHOUT ROWID;
    CREATE INDEX pending_call_deadlines ON pending_calls(ring_until);
    CREATE TABLE closed_calls (
        chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
        call_id TEXT NOT NULL,
        keep_until INTEGER NOT NULL,
        PRIMARY KEY(chat_id, call_id)
    ) WITHOUT ROWID;
    CREATE INDEX closed_call_deadlines ON closed_calls(keep_until);";

pub(crate) struct Pending {
    pub chat: String,
    pub id: String,
    pub subject: [u8; 32],
    pub offer: String,
    pub video: bool,
    pub sent_at: u64,
    pub ring_until: u64,
}

fn pending(row: &Row<'_>) -> rusqlite::Result<Pending> {
    Ok(Pending {
        chat: row.get(0)?,
        id: row.get(1)?,
        subject: row.get(2)?,
        offer: row.get(3)?,
        video: row.get(4)?,
        sent_at: read_uint(row, 5)?,
        ring_until: read_uint(row, 6)?,
    })
}

const SELECT: &str =
    "SELECT chat_id, call_id, subject, offer, video, sent_at, ring_until FROM pending_calls";

pub(crate) fn get(conn: &Connection, chat: &str, id: &str) -> Result<Option<Pending>, StoreError> {
    Ok(conn
        .prepare_cached(&format!("{SELECT} WHERE chat_id = ?1 AND call_id = ?2"))?
        .query_row(params![chat, id], pending)
        .optional()?)
}

pub(crate) const EXPIRY_BATCH: usize = 16;

pub(crate) fn expiring(conn: &Connection, now: u64) -> Result<Vec<Pending>, StoreError> {
    let mut stmt = conn.prepare_cached(&format!(
        "{SELECT}
        WHERE ring_until <= ?1 ORDER BY ring_until, chat_id, call_id LIMIT ?2"
    ))?;
    Ok(stmt
        .query_map(params![sql_uint(now)?, EXPIRY_BATCH as i64], pending)?
        .collect::<Result<_, _>>()?)
}

pub(crate) fn ringing(conn: &Connection, now: u64) -> Result<Option<Pending>, StoreError> {
    Ok(conn
        .prepare_cached(&format!(
            "{SELECT}
        WHERE ring_until > ?1 ORDER BY ring_until, chat_id, call_id LIMIT 1"
        ))?
        .query_row([sql_uint(now)?], pending)
        .optional()?)
}

pub(crate) fn has_fresh(conn: &Connection, now: u64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_calls WHERE ring_until > ?1)",
        [sql_uint(now)?],
        |row| row.get(0),
    )?)
}

pub(crate) fn insert(conn: &Connection, row: &Pending) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO pending_calls (chat_id, call_id, subject, offer, video, sent_at, ring_until)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            row.chat,
            row.id,
            row.subject.as_slice(),
            row.offer,
            row.video,
            sql_uint(row.sent_at)?,
            sql_uint(row.ring_until)?
        ],
    )?;
    Ok(())
}

pub(crate) fn presented(
    conn: &Connection,
    chat: &str,
    id: &str,
    now: u64,
) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE pending_calls SET presented = 1
        WHERE chat_id = ?1 AND call_id = ?2 AND ring_until > ?3",
        params![chat, id, sql_uint(now)?],
    )? != 0)
}

pub(crate) fn is_ringing(
    conn: &Connection,
    chat: &str,
    id: &str,
    now: u64,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM pending_calls
        WHERE chat_id = ?1 AND call_id = ?2 AND presented AND ring_until > ?3)",
        )?
        .query_row(params![chat, id, sql_uint(now)?], |row| row.get(0))?)
}

pub(crate) fn clear_expired(
    conn: &Connection,
    id: &str,
    now: u64,
) -> Result<Vec<(String, String)>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "UPDATE pending_calls SET presented = 0
        WHERE call_id = ?1 AND ring_until <= ?2 AND presented RETURNING chat_id, call_id",
    )?;
    Ok(stmt
        .query_map(params![id, sql_uint(now)?], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<Result<_, _>>()?)
}

pub(crate) fn closed(
    conn: &Connection,
    chat: &str,
    id: &str,
    now: u64,
) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM closed_calls
        WHERE chat_id = ?1 AND call_id = ?2 AND keep_until > ?3)",
        params![chat, id, sql_uint(now)?],
        |row| row.get(0),
    )?)
}

/// Return whether a native drawer could already hold this exact ring.
pub(crate) fn close(
    conn: &Connection,
    chat: &str,
    id: &str,
    now: u64,
    until: u64,
) -> Result<bool, StoreError> {
    conn.execute(
        "DELETE FROM closed_calls WHERE keep_until <= ?1",
        [sql_uint(now)?],
    )?;
    conn.execute("INSERT INTO closed_calls (chat_id, call_id, keep_until) VALUES (?1, ?2, ?3)
        ON CONFLICT(chat_id, call_id) DO UPDATE SET keep_until = max(keep_until, excluded.keep_until)",
        params![chat, id, sql_uint(until)?])?;
    Ok(conn
        .query_row(
            "DELETE FROM pending_calls WHERE chat_id = ?1 AND call_id = ?2 RETURNING presented",
            params![chat, id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

pub(crate) fn reset(conn: &Connection) -> Result<Vec<(String, String)>, StoreError> {
    let mut stmt =
        conn.prepare_cached("DELETE FROM pending_calls RETURNING chat_id, call_id, presented")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get::<_, bool>(2)?))
    })?;
    let mut presented = Vec::new();
    for row in rows {
        let (chat, id, showed) = row?;
        if showed {
            presented.push((chat, id));
        }
    }
    Ok(presented)
}
