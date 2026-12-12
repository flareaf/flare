//! What waits to be sent (docs/guidelines/delivery.md D15–D17). A message
//! waits as plaintext inside the encrypted store and is encrypted when it
//! is sent, for the epoch the group is in then; once encrypted, a retry
//! repeats the same bytes, token and idempotency key, so a send lost on the
//! way is delivered once. A commit keeps its intent before and after it
//! gets bytes, so it can wait its turn or be rebuilt after a lost race.

mod agent_control;
pub(crate) use agent_control::{ProposalWork, control_is_current, queue_control, queue_proposal};
mod changes;
pub use changes::fail_chat;
pub(crate) use changes::{
    discard_unaccepted_removal, fail_chat_messages, first_removal_post, has_pending_agent_add,
    removal_posted,
};
mod commit_rows;
pub(crate) use commit_rows::prepared_commit;
pub(crate) mod dispatch;
mod revocations;
pub(crate) use revocations::{continue_commit, finish_intent, park, unpark};

use rusqlite::{Connection, OptionalExtension, Row, params, types::ValueRef};

use super::StoreError;
use crate::codec::new_id;
use crate::sync::commit::{Built, CommitIntent};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Message,
    Commit,
    Control,
    Proposal,
}

fn read_kind(row: &Row<'_>, index: usize) -> rusqlite::Result<Kind> {
    match row.get_ref(index)? {
        ValueRef::Text(b"message") => Ok(Kind::Message),
        ValueRef::Text(b"commit") => Ok(Kind::Commit),
        ValueRef::Text(b"control") => Ok(Kind::Control),
        ValueRef::Text(b"proposal") => Ok(Kind::Proposal),
        other => Err(rusqlite::Error::InvalidColumnType(
            index,
            "kind".into(),
            other.data_type(),
        )),
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub seq: i64,
    /// The idempotency key of the current bytes.
    pub key: String,
    pub chat_id: String,
    pub kind: Kind,
    /// The message this sends, when a person sees it in the chat.
    pub message_id: Option<String>,
    pub plaintext: Option<Vec<u8>>,
    /// The delivery token the bytes were made for; `None` until encrypted.
    pub token: Option<Vec<u8>>,
    pub body: Option<Vec<u8>>,
    pub epoch: Option<u64>,
    pub created_at: u64,
    pub not_before: u64,
    pub intent: Option<CommitIntent>,
    pub remade: u32,
    pub(crate) parked: bool,
}

const ENTRY: &str = "SELECT seq, key, chat_id, kind, message_id, plaintext, token, body,
    created_at, not_before, intent, remade, epoch, parked_epoch IS NOT NULL FROM outbox";

fn entry(row: &Row<'_>) -> rusqlite::Result<Entry> {
    let intent: Option<String> = row.get(10)?;
    Ok(Entry {
        seq: row.get(0)?,
        key: row.get(1)?,
        chat_id: row.get(2)?,
        kind: read_kind(row, 3)?,
        message_id: row.get(4)?,
        plaintext: row.get(5)?,
        token: row.get(6)?,
        body: row.get(7)?,
        created_at: row.get::<_, i64>(8)? as u64,
        not_before: row.get::<_, i64>(9)? as u64,
        intent: intent.and_then(|value| serde_json::from_str(&value).ok()),
        remade: row.get(11)?,
        epoch: row.get::<_, Option<i64>>(12)?.map(|epoch| epoch as u64),
        parked: row.get(13)?,
    })
}

pub fn queue_message(
    conn: &Connection,
    chat_id: &str,
    message_id: Option<&str>,
    plaintext: &[u8],
    now: u64,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO outbox (key, chat_id, kind, message_id, plaintext, created_at)
         VALUES (?1, ?2, 'message', ?3, ?4, ?5)",
        params![new_id(), chat_id, message_id, plaintext, now as i64],
    )?;
    Ok(())
}

/// A removed message cannot leave queued edits; full erasure also drops
/// reactions. Either cancels a pin or unpin the cell cannot have accepted;
/// one that may be there already is replayed with the same bytes.
pub(crate) fn cancel_targeted_actions(
    conn: &Connection,
    chat_id: &str,
    id: &str,
    erase_reactions: bool,
) -> Result<(), StoreError> {
    conn.prepare_cached(
        "DELETE FROM outbox WHERE chat_id = ?1 AND kind = 'message' AND message_id IS NULL
         AND CASE WHEN json_valid(CAST(plaintext AS TEXT)) THEN
             (json_extract(CAST(plaintext AS TEXT), '$.kind') = 'edit'
              OR (?3 AND json_extract(CAST(plaintext AS TEXT), '$.kind') = 'reaction')
              OR (json_extract(CAST(plaintext AS TEXT), '$.kind') = 'pin'
                  AND NOT EXISTS (SELECT 1 FROM pin_sends s
                      WHERE s.seq = outbox.seq AND s.exposed = 1)))
             AND json_extract(CAST(plaintext AS TEXT), '$.target') = ?2
         END",
    )?
    .execute(params![chat_id, id, erase_reactions])?;
    Ok(())
}

/// Control proposals are signed MLS bytes, not application envelopes.
pub(crate) fn queue_sealed(
    conn: &Connection,
    chat_id: &str,
    token: &[u8],
    body: &[u8],
    epoch: u64,
    now: u64,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO outbox (key, chat_id, kind, token, body, epoch, created_at)
         VALUES (?1, ?2, 'message', ?3, ?4, ?5, ?6)",
        params![new_id(), chat_id, token, body, epoch as i64, now as i64],
    )?;
    Ok(())
}

pub(crate) fn delete_sealed_proposals(conn: &Connection, chat_id: &str) -> Result<(), StoreError> {
    conn.execute(
        "DELETE FROM outbox WHERE chat_id = ?1 AND kind = 'message'
         AND plaintext IS NULL AND message_id IS NULL",
        [chat_id],
    )?;
    Ok(())
}

pub fn queue_commit(
    conn: &Connection,
    chat_id: &str,
    built: &Built,
    intent: &CommitIntent,
    now: u64,
) -> Result<(), StoreError> {
    let intent = serde_json::to_string(intent).map_err(|_| StoreError::Db)?;
    conn.execute(
        "INSERT INTO outbox (key, chat_id, kind, token, body, epoch, created_at, intent)
         VALUES (?1, ?2, 'commit', ?3, ?4, ?5, ?6, ?7)",
        params![
            new_id(),
            chat_id,
            built.token,
            built.body,
            built.epoch as i64,
            now as i64,
            intent
        ],
    )?;
    Ok(())
}

pub(crate) fn queue_intent(
    conn: &Connection,
    chat_id: &str,
    intent: &CommitIntent,
    now: u64,
) -> Result<(), StoreError> {
    let intent = serde_json::to_string(intent).map_err(|_| StoreError::Db)?;
    conn.execute(
        "INSERT INTO outbox (key, chat_id, kind, created_at, intent)
         VALUES (?1, ?2, 'commit', ?3, ?4)",
        params![new_id(), chat_id, now as i64, intent],
    )?;
    Ok(())
}

pub struct Due {
    pub seq: i64,
    pub chat_id: String,
    pub not_before: u64,
    pub(crate) kind: Kind,
}

/// Everything not given up on, in the order it was queued. Read ciphertext
/// only for entries that reach their turn.
pub fn due(conn: &Connection, now: u64) -> Result<Vec<Due>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT seq, chat_id, not_before, kind FROM outbox
         WHERE failed = 0 AND (parked_epoch IS NULL OR not_before <= ?1)
         ORDER BY parked_epoch IS NULL, seq",
    )?;
    let rows = statement.query_map([super::sql_uint(now)?], |row| {
        Ok(Due {
            seq: row.get(0)?,
            chat_id: row.get(1)?,
            not_before: row.get::<_, i64>(2)? as u64,
            kind: read_kind(row, 3)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn get(conn: &Connection, seq: i64) -> Result<Option<Entry>, StoreError> {
    let row = conn
        .query_row(
            &format!("{ENTRY} WHERE seq = ?1 AND failed = 0"),
            params![seq],
            entry,
        )
        .optional()?;
    Ok(row)
}

pub fn for_message(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<Option<Entry>, StoreError> {
    let row = conn
        .query_row(
            &format!("{ENTRY} WHERE chat_id = ?1 AND message_id = ?2"),
            params![chat_id, message_id],
            entry,
        )
        .optional()?;
    Ok(row)
}

pub fn commit_waiting(conn: &Connection, chat_id: &str) -> Result<bool, StoreError> {
    commit_before(conn, chat_id, i64::MAX)
}

pub fn commit_before(conn: &Connection, chat_id: &str, seq: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM outbox
         WHERE chat_id = ?1 AND seq < ?2 AND kind = 'commit' AND failed = 0
           AND parked_epoch IS NULL)",
        params![chat_id, seq],
        |row| row.get(0),
    )?)
}

/// A still unsealed Update will load the latest durable host credential.
/// A sealed update may carry an older credential and does not cover it.
pub(crate) fn has_pending_self_update(
    conn: &Connection,
    chat_id: &str,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM outbox WHERE chat_id = ?1 AND kind = 'commit'
            AND failed = 0 AND body IS NULL AND json_extract(intent, '$.kind') = 'update')",
        )?
        .query_row([chat_id], |row| row.get(0))?)
}

/// The message was encrypted for an epoch: these bytes, under a new key.
pub fn sealed(
    conn: &Connection,
    seq: i64,
    token: &[u8],
    body: &[u8],
    epoch: u64,
) -> Result<String, StoreError> {
    let key = new_id();
    conn.execute(
        "UPDATE outbox SET key = ?2, token = ?3, body = ?4, epoch = ?5
         WHERE seq = ?1",
        params![seq, key, token, body, epoch as i64],
    )?;
    Ok(key)
}

/// The epoch moved before the cell took the bytes: encrypt again. The cell
/// answered for this key, so no earlier attempt of a pin was accepted.
pub fn unseal(conn: &Connection, seq: i64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE outbox SET token = NULL, body = NULL, epoch = NULL, remade = remade + 1, removal_posted = 0
         WHERE seq = ?1 AND failed = 0",
        params![seq],
    )?;
    conn.execute("UPDATE pin_sends SET exposed = 0 WHERE seq = ?1", [seq])?;
    Ok(())
}

pub fn tried(conn: &Connection, seq: i64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE outbox SET attempts = attempts + 1 WHERE seq = ?1",
        params![seq],
    )?;
    Ok(())
}

pub fn wait(conn: &Connection, seq: i64, now: u64, delay: u64) -> Result<(), StoreError> {
    let until = now.saturating_add(delay);
    conn.execute(
        "UPDATE outbox SET not_before = ?2, retry_delay = ?3, attempts = attempts + 1
         WHERE seq = ?1",
        params![
            seq,
            i64::try_from(until).unwrap_or(i64::MAX),
            i64::try_from(delay).unwrap_or(i64::MAX),
        ],
    )?;
    Ok(())
}

/// A restarted device may have corrected its clock. Don't extend a wait
/// beyond the original delay, or move an already elapsed deadline later.
pub fn restore_waits(conn: &Connection, now: u64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE outbox SET not_before = ?1 + retry_delay
         WHERE failed = 0 AND retry_delay > 0 AND not_before - ?1 > retry_delay",
        [i64::try_from(now).unwrap_or(i64::MAX)],
    )?;
    Ok(())
}

pub fn clear_wait(conn: &Connection, seq: i64, now: u64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE outbox SET not_before = 0, retry_delay = 0 WHERE seq = ?1 AND not_before <= ?2",
        params![seq, now as i64],
    )?;
    Ok(())
}

/// Only a chat's first live entry can wake the loop. Include elapsed
/// deadlines: a mailbox item can cross one while the loop is processing it.
pub fn next_wait(conn: &Connection) -> Result<Option<u64>, StoreError> {
    let next = conn.query_row(
        "SELECT min(head.not_before) FROM outbox head
         WHERE head.failed = 0 AND head.not_before > 0
             AND (head.parked_epoch IS NOT NULL OR NOT EXISTS (
                 SELECT 1 FROM outbox earlier WHERE earlier.chat_id = head.chat_id
                     AND earlier.seq < head.seq AND earlier.failed = 0
                     AND earlier.parked_epoch IS NULL
             ))",
        [],
        |row| row.get::<_, Option<i64>>(0),
    )?;
    Ok(next.map(|next| next as u64))
}

pub(crate) fn host_send_failed(conn: &Connection, seq: i64) -> Result<Option<bool>, StoreError> {
    Ok(conn
        .prepare_cached("SELECT failed FROM outbox WHERE seq = ?1")?
        .query_row([seq], |row| row.get(0))
        .optional()?)
}

pub fn fail(conn: &Connection, seq: i64) -> Result<(), StoreError> {
    super::outbox_trees::remove(conn, seq)?;
    conn.execute("UPDATE outbox SET failed = 1 WHERE seq = ?1", params![seq])?;
    Ok(())
}

/// A person asked to try a failed send again: encrypted afresh, unless a
/// post of its bytes may be at the cell, which only replays them (D17).
pub fn retry(conn: &Connection, seq: i64, now: u64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE outbox SET failed = 0, attempts = 0, not_before = 0, retry_delay = 0,
             remade = 0, created_at = ?2, token = CASE WHEN ?3 THEN token END,
             body = CASE WHEN ?3 THEN body END, epoch = CASE WHEN ?3 THEN epoch END
         WHERE seq = ?1",
        params![seq, now as i64, dispatch::replays(conn, seq)?],
    )?;
    Ok(())
}

pub fn remove(conn: &Connection, seq: i64) -> Result<(), StoreError> {
    conn.execute("DELETE FROM outbox WHERE seq = ?1", params![seq])?;
    Ok(())
}

#[cfg(test)]
mod tests;
