//! Authenticated offers, acknowledgement and retry state for a pre-F1 direct
//! (docs/guidelines/envelopes.md E2, E4; delivery.md D15).

use rusqlite::{Connection, OptionalExtension, params};

use super::StoreError;
use crate::sync::commit::CommitIntent;

pub(crate) fn get(
    conn: &Connection,
    chat: &str,
    leaf: &[u8],
) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT member_ref FROM legacy_refs WHERE chat_id = ?1 AND leaf_key = ?2",
            params![chat, leaf],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn record(
    conn: &Connection,
    chat: &str,
    leaf: &[u8],
    reference: &str,
) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "INSERT INTO legacy_refs (chat_id, leaf_key, member_ref) VALUES (?1, ?2, ?3)
         ON CONFLICT(chat_id, leaf_key) DO NOTHING",
        params![chat, leaf, reference],
    )? == 1)
}

pub(crate) fn acknowledged(
    conn: &Connection,
    chat: &str,
    peer: &[u8; 32],
    tag: &str,
) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM legacy_refs
         WHERE chat_id = ?1 AND leaf_key = ?2 AND ack_pair = ?3)",
        params![chat, peer, tag],
        |row| row.get(0),
    )?)
}

pub(crate) fn acknowledge(
    conn: &Connection,
    chat: &str,
    peer: &[u8; 32],
    tag: &str,
) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE legacy_refs SET ack_pair = ?3
         WHERE chat_id = ?1 AND leaf_key = ?2 AND ack_pair IS NOT ?3",
        params![chat, peer, tag],
    )? == 1)
}

/// The regular outbox handles transient retries. A permanently refused
/// commit must not grow another failed row on every advertisement tick.
pub(crate) fn commit_failed(
    conn: &Connection,
    chat: &str,
    intent: &CommitIntent,
    epoch: u64,
) -> Result<bool, StoreError> {
    let intent = serde_json::to_string(intent).map_err(|_| StoreError::Db)?;
    let epoch = i64::try_from(epoch).map_err(|_| StoreError::Db)?;
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM outbox
         WHERE chat_id = ?1 AND kind = 'commit' AND failed = 1 AND intent = ?2 AND epoch = ?3)",
        params![chat, intent, epoch],
        |row| row.get(0),
    )?)
}

pub(crate) fn retry_offer(conn: &Connection, chat: &str, own: &[u8; 32]) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE legacy_refs SET offer_at = NULL, offer_attempts = 0
         WHERE chat_id = ?1 AND leaf_key = ?2",
        params![chat, own],
    )?;
    Ok(())
}

pub(crate) struct Retry {
    pub queued_at: Option<u64>,
    pub attempts: u32,
}

/// A live outbox row already owns the attempt, including network retries.
pub(crate) fn retry_state(
    conn: &Connection,
    chat: &str,
    own: &[u8; 32],
    epoch: u64,
) -> Result<Option<Retry>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT offer_epoch, offer_at, offer_attempts FROM legacy_refs
             WHERE chat_id = ?1 AND leaf_key = ?2 AND NOT EXISTS (
                 SELECT 1 FROM outbox WHERE seq = legacy_refs.offer_seq AND failed = 0
             )",
            params![chat, own],
            |row| {
                Ok(if read_u64(row, 0)? == Some(epoch) {
                    Retry {
                        queued_at: read_u64(row, 1)?,
                        attempts: row.get(2)?,
                    }
                } else {
                    Retry {
                        queued_at: None,
                        attempts: 0,
                    }
                })
            },
        )
        .optional()?)
}

fn read_u64(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    row.get::<_, Option<i64>>(index)?
        .map(|value| {
            u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
        })
        .transpose()
}

pub(crate) fn queue_offer(
    conn: &Connection,
    chat: &str,
    own: &[u8; 32],
    bytes: &[u8],
    epoch: u64,
    now: u64,
    attempts: u32,
) -> Result<(), StoreError> {
    let epoch = i64::try_from(epoch).map_err(|_| StoreError::Db)?;
    let queued_at = i64::try_from(now).map_err(|_| StoreError::Db)?;
    conn.execute(
        "DELETE FROM outbox WHERE failed = 1 AND seq = (
            SELECT offer_seq FROM legacy_refs WHERE chat_id = ?1 AND leaf_key = ?2
        )",
        params![chat, own],
    )?;
    super::outbox::queue_message(conn, chat, None, bytes, now)?;
    let seq = conn.last_insert_rowid();
    conn.execute(
        "UPDATE legacy_refs
         SET offer_epoch = ?3, offer_at = ?4, offer_attempts = ?5, offer_seq = ?6
         WHERE chat_id = ?1 AND leaf_key = ?2",
        params![chat, own, epoch, queued_at, attempts, seq],
    )?;
    Ok(())
}

pub(crate) fn clear(conn: &Connection, chat: &str) -> Result<(), StoreError> {
    conn.execute(
        "DELETE FROM outbox WHERE seq IN (SELECT offer_seq FROM legacy_refs WHERE chat_id = ?1)",
        [chat],
    )?;
    conn.execute("DELETE FROM legacy_refs WHERE chat_id = ?1", [chat])?;
    Ok(())
}

pub(crate) fn candidates(conn: &Connection) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id FROM chats WHERE kind = 'person' AND group_id IS NOT NULL AND state = 'active'",
    )?;
    Ok(stmt
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?)
}
