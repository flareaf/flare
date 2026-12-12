//! The host's own receipt for a send of its agent's that ended without a
//! sponsor's verdict: the send's id and how it ended, kept for the consumer
//! that made the send until it checkpoints past it, across restarts
//! (ARCHITECTURE.md §6; agents.md A1, A4; envelopes.md E2).

use rusqlite::{Connection, OptionalExtension, params};

use crate::clock::unix_millis;
use crate::store::{StoreError, read_uint, sql_uint};

/// Who made a send: one OAuth family over HTTP, or the stdio harness. A
/// hold made before consumers were kept belongs to the stdio one.
pub(in crate::store) const RECEIPTS_MIGRATION: &str = "CREATE TABLE host_receipts (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    send_id TEXT NOT NULL UNIQUE,
    consumer TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK (outcome IN ('sent', 'failed', 'too_large')),
    max_bytes INTEGER CHECK (max_bytes IS NULL OR (max_bytes >= 0 AND outcome = 'too_large')),
    at INTEGER NOT NULL CHECK (at > 0)
) STRICT;
CREATE INDEX host_receipts_by_consumer ON host_receipts (consumer, seq);
ALTER TABLE host_holds ADD COLUMN consumer TEXT;";

/// How a send ended, as its host saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Sent,
    Failed,
    /// A cell refused its size; `max` when the refusal said.
    TooLarge(Option<u64>),
}

/// Records how `send_id`, a send into `chat_id`, ended; once per send, for
/// the consumer the hold names.
pub(crate) fn record(
    conn: &Connection,
    send_id: &str,
    chat_id: &str,
    outcome: Outcome,
) -> Result<(), StoreError> {
    let (name, max) = match outcome {
        Outcome::Sent => ("sent", None),
        Outcome::Failed => ("failed", None),
        Outcome::TooLarge(max) => ("too_large", max.map(sql_uint).transpose()?),
    };
    conn.prepare_cached(
        "INSERT INTO host_receipts (send_id, consumer, chat_id, outcome, max_bytes, at)
         VALUES (?1, coalesce((SELECT consumer FROM host_holds WHERE id = ?1), ?6),
                 ?2, ?3, ?4, ?5)
         ON CONFLICT (send_id) DO NOTHING",
    )?
    .execute(params![
        send_id,
        chat_id,
        name,
        max,
        sql_uint(unix_millis().max(1))?,
        crate::agents::host::STDIO_CONSUMER,
    ])?;
    Ok(())
}

/// The consumer that made the send `id`, kept with its hold.
pub(crate) fn set_consumer(conn: &Connection, id: &str, consumer: &str) -> Result<(), StoreError> {
    conn.prepare_cached("UPDATE host_holds SET consumer = ?2 WHERE id = ?1")?
        .execute(params![id, consumer])?;
    Ok(())
}

pub(crate) struct Receipt {
    pub seq: i64,
    pub send_id: String,
    pub chat_id: String,
    pub outcome: Outcome,
    /// Unix milliseconds.
    pub at: u64,
}

/// `consumer`'s receipts after `since`, oldest first; never another's.
pub(crate) fn since(
    conn: &Connection,
    consumer: &str,
    since: i64,
) -> Result<Vec<Receipt>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT seq, send_id, chat_id, outcome, max_bytes, at FROM host_receipts
         WHERE consumer = ?1 AND seq > ?2 ORDER BY seq",
    )?;
    let rows = statement.query_map(params![consumer, since], |row| {
        let max = row.get::<_, Option<i64>>(4)?.map(|max| max as u64);
        let outcome = read_outcome(row.get_ref(3)?, max);
        Ok(Receipt {
            seq: row.get(0)?,
            send_id: row.get(1)?,
            chat_id: row.get(2)?,
            outcome,
            at: read_uint(row, 5)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// How the send `id` ended, while its receipt is kept.
pub(crate) fn outcome(conn: &Connection, id: &str) -> Result<Option<Outcome>, StoreError> {
    Ok(conn
        .prepare_cached("SELECT outcome, max_bytes FROM host_receipts WHERE send_id = ?1")?
        .query_row([id], |row| {
            let max = row.get::<_, Option<i64>>(1)?.map(|max| max as u64);
            Ok(read_outcome(row.get_ref(0)?, max))
        })
        .optional()?)
}

fn read_outcome(value: rusqlite::types::ValueRef<'_>, max: Option<u64>) -> Outcome {
    match value {
        rusqlite::types::ValueRef::Text(b"sent") => Outcome::Sent,
        rusqlite::types::ValueRef::Text(b"too_large") => Outcome::TooLarge(max),
        _ => Outcome::Failed,
    }
}

/// The newest receipt's position ever, handed out or not.
pub(crate) fn position(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn
        .prepare_cached("SELECT seq FROM sqlite_sequence WHERE name = 'host_receipts'")?
        .query_row([], |row| row.get(0))
        .optional()?
        .unwrap_or(0))
}

/// `consumer` checkpointed past `seq`: its receipts through it are not kept;
/// another consumer's are untouched.
pub(crate) fn seen(conn: &Connection, consumer: &str, seq: i64) -> Result<(), StoreError> {
    conn.prepare_cached("DELETE FROM host_receipts WHERE consumer = ?1 AND seq <= ?2")?
        .execute(params![consumer, seq])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    #[test]
    fn a_receipt_is_its_consumers_alone() -> Result<(), StoreError> {
        let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
        let store = Store::open(&dir.path().join("flare.db"), &[7; 32])?;
        let conn = store.conn();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO host_holds (id, chat_id, group_key, joined_after, state)
             VALUES ('a', 'c', x'00', 0, 'approved'), ('b', 'c', x'00', 0, 'approved');",
        )?;
        set_consumer(conn, "a", "family-a")?;
        record(conn, "a", "c", Outcome::TooLarge(None))?;
        record(conn, "a", "c", Outcome::Sent)?;
        // A hold with no consumer kept is the stdio harness's.
        record(conn, "b", "c", Outcome::Failed)?;
        let of = |consumer| -> Result<Vec<(String, Outcome)>, StoreError> {
            Ok(since(conn, consumer, 0)?
                .into_iter()
                .map(|row| (row.send_id, row.outcome))
                .collect())
        };
        assert_eq!(of("family-a")?, [("a".to_owned(), Outcome::TooLarge(None))]);
        assert_eq!(of("stdio")?, [("b".to_owned(), Outcome::Failed)]);
        assert_eq!(outcome(conn, "a")?, Some(Outcome::TooLarge(None)));
        // Another consumer's checkpoint leaves it; its own drops it.
        seen(conn, "family-b", i64::MAX)?;
        seen(conn, "stdio", i64::MAX)?;
        assert_eq!(of("family-a")?.len(), 1);
        assert!(of("stdio")?.is_empty());
        seen(conn, "family-a", position(conn)?)?;
        assert!(of("family-a")?.is_empty());
        Ok(())
    }
}
