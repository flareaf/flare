//! Native progressive-video state beside an incoming row: its checked
//! commitments, and the receipt a progressive transfer owes its relay
//! (docs/guidelines/envelopes.md E2, E12; docs/guidelines/delivery.md D13).
//! A receipt names its exact transfer: while that transfer runs it is the
//! row's persisted token-only mode, it becomes payable in the transaction
//! that settles that transfer cached, and it goes with that transfer.
//! Nothing here reaches a view. Every build drains it; only the
//! progressive-video build writes it.

use std::path::PathBuf;

use rusqlite::{Connection, OptionalExtension, params};

use super::super::{StoreError, read_uint, sql_uint};
use super::incoming::File;
use crate::outcome::AttachmentState;

/// Appended to the schema: the receipt's transfer and whether it is
/// payable. A receipt from before it is bound to its row's current
/// transfer, payable only if that copy is already cached.
pub(crate) const TRANSFER_MIGRATION: &str = "
    ALTER TABLE progressive_reads ADD COLUMN transfer_id TEXT;
    ALTER TABLE progressive_reads ADD COLUMN payable INTEGER NOT NULL DEFAULT 0
        CHECK (payable IN (0, 1));
    UPDATE progressive_reads AS r SET
        transfer_id = (SELECT a.transfer_id FROM attachments a
                       WHERE (a.chat_id, a.message_id, a.idx) = (r.chat_id, r.message_id, r.idx)),
        payable = EXISTS (SELECT 1 FROM attachments a
                          WHERE (a.chat_id, a.message_id, a.idx) = (r.chat_id, r.message_id, r.idx)
                            AND a.state = 'cached');";

/// The commitments the bound row's pointer carried, for exactly its digest.
#[cfg(feature = "progressive-video")]
pub(crate) fn commitments(conn: &Connection, file: &File) -> Result<Option<Vec<u8>>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT progressive FROM attachments
             WHERE (chat_id, message_id, idx) = (?1, ?2, ?3) AND digest = ?4",
        )?
        .query_row(
            params![file.chat_id, file.message_id, file.index, file.blob.digest],
            |row| row.get::<_, Option<Vec<u8>>>(0),
        )
        .optional()?
        .flatten())
}

/// Before the first read of a token-only transfer: from here on the row's
/// transfer resumes token-only, and owes its relay one counted read once
/// it is cached. Only the transfer the row is bound to can begin.
#[cfg(feature = "progressive-video")]
pub(crate) fn begin(conn: &Connection, file: &File) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "INSERT OR REPLACE INTO progressive_reads
                 (chat_id, message_id, idx, digest, due_at, attempts, transfer_id, payable)
             SELECT chat_id, message_id, idx, digest, 0, 0, transfer_id, 0 FROM attachments
             WHERE (chat_id, message_id, idx) = (?1, ?2, ?3) AND digest = ?4
               AND transfer_id = ?5 AND state IN ('remote', 'downloading')",
        )?
        .execute(params![
            file.chat_id,
            file.message_id,
            file.index,
            file.blob.digest,
            file.transfer_id
        ])?
        != 0)
}

/// Whether this exact transfer began token-only and has not settled.
pub(crate) fn resumes(conn: &Connection, file: &File) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT 1 FROM progressive_reads
             WHERE (chat_id, message_id, idx) = (?1, ?2, ?3) AND digest = ?4
               AND transfer_id = ?5 AND payable = 0",
        )?
        .exists(params![
            file.chat_id,
            file.message_id,
            file.index,
            file.blob.digest,
            file.transfer_id
        ])?)
}

/// In the transaction that settles this exact transfer: cached makes its
/// receipt payable, failed or gone drops it, a retry keeps it.
pub(crate) fn settle(
    conn: &Connection,
    file: &File,
    state: AttachmentState,
) -> Result<(), StoreError> {
    let sql = match state {
        AttachmentState::Cached => {
            "UPDATE progressive_reads SET payable = 1, due_at = 0, attempts = 0
             WHERE (chat_id, message_id, idx) = (?1, ?2, ?3) AND digest = ?4 AND transfer_id = ?5"
        }
        AttachmentState::Failed | AttachmentState::Gone => {
            "DELETE FROM progressive_reads
             WHERE (chat_id, message_id, idx) = (?1, ?2, ?3) AND digest = ?4 AND transfer_id = ?5"
        }
        _ => return Ok(()),
    };
    conn.prepare_cached(sql)?.execute(params![
        file.chat_id,
        file.message_id,
        file.index,
        file.blob.digest,
        file.transfer_id
    ])?;
    Ok(())
}

/// This transfer goes on as an ordinary signed read, which counts itself:
/// it owes nothing more and no longer resumes token-only.
pub(crate) fn forget(conn: &Connection, file: &File) -> Result<(), StoreError> {
    settle(conn, file, AttachmentState::Failed)
}

/// One payable receipt, for the copy its transfer settled.
pub(crate) struct Owed {
    pub chat_id: String,
    pub message_id: String,
    pub index: u32,
    pub digest: [u8; 32],
    pub transfer_id: String,
    pub path: PathBuf,
    pub blob_id: String,
    pub sealed_len: u64,
    pub attempts: u32,
}

/// Drop every receipt whose exact transfer is no longer the row's: the row
/// was cleared, replaced, retired or deleted, or it failed. A transfer
/// still running or awaiting settlement keeps its receipt, as does a
/// cached copy.
pub(crate) fn sweep(conn: &Connection) -> Result<(), StoreError> {
    conn.prepare_cached(
        "DELETE FROM progressive_reads AS r WHERE NOT EXISTS (
             SELECT 1 FROM attachments a
             WHERE (a.chat_id, a.message_id, a.idx) = (r.chat_id, r.message_id, r.idx)
               AND a.digest = r.digest AND a.transfer_id = r.transfer_id
               AND a.blob_id IS NOT NULL AND a.local_path IS NOT NULL
               AND CASE r.payable WHEN 1 THEN a.state = 'cached'
                   ELSE a.state IN ('remote', 'downloading') END)",
    )?
    .execute([])?;
    Ok(())
}

/// The next payable receipt that is due, with its row's current copy. The
/// caller checks the row's visibility and its file before signing.
pub(crate) fn next(conn: &Connection, now_ms: u64) -> Result<Option<Owed>, StoreError> {
    sweep(conn)?;
    Ok(conn
        .prepare_cached(
            "SELECT r.chat_id, r.message_id, r.idx, r.digest, r.transfer_id, a.local_path,
                    a.blob_id, a.sealed_len, r.attempts
             FROM progressive_reads r
             JOIN attachments a ON (a.chat_id, a.message_id, a.idx) = (r.chat_id, r.message_id, r.idx)
             WHERE r.payable = 1 AND r.due_at <= ?1
             ORDER BY r.due_at, r.chat_id, r.message_id, r.idx LIMIT 1",
        )?
        .query_row(params![sql_uint(now_ms)?], |row| {
            Ok(Owed {
                chat_id: row.get(0)?,
                message_id: row.get(1)?,
                index: row.get(2)?,
                digest: row.get(3)?,
                transfer_id: row.get(4)?,
                path: PathBuf::from(row.get::<_, String>(5)?),
                blob_id: row.get(6)?,
                sealed_len: read_uint(row, 7)?,
                attempts: row.get(8)?,
            })
        })
        .optional()?)
}

/// Whether this exact receipt is still held and payable.
pub(crate) fn holds(conn: &Connection, owed: &Owed) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT 1 FROM progressive_reads
             WHERE (chat_id, message_id, idx) = (?1, ?2, ?3) AND digest = ?4
               AND transfer_id = ?5 AND payable = 1",
        )?
        .exists(params![
            owed.chat_id,
            owed.message_id,
            owed.index,
            owed.digest,
            owed.transfer_id
        ])?)
}

/// When the next deferred payable receipt is due, if any.
pub(crate) fn next_due(conn: &Connection) -> Result<Option<u64>, StoreError> {
    let next: Option<i64> = conn
        .prepare_cached("SELECT min(due_at) FROM progressive_reads WHERE payable = 1")?
        .query_row([], |row| row.get(0))?;
    Ok(next.and_then(|at| u64::try_from(at).ok()))
}

/// The read was counted, the relay no longer holds the blob, or the copy
/// may no longer be paid for: either way nothing is owed.
pub(crate) fn paid(conn: &Connection, owed: &Owed) -> Result<(), StoreError> {
    conn.prepare_cached(
        "DELETE FROM progressive_reads
         WHERE (chat_id, message_id, idx) = (?1, ?2, ?3) AND digest = ?4 AND transfer_id = ?5",
    )?
    .execute(params![
        owed.chat_id,
        owed.message_id,
        owed.index,
        owed.digest,
        owed.transfer_id
    ])?;
    Ok(())
}

pub(crate) fn defer(conn: &Connection, owed: &Owed, due_ms: u64) -> Result<(), StoreError> {
    conn.prepare_cached(
        "UPDATE progressive_reads SET due_at = ?6, attempts = attempts + 1
         WHERE (chat_id, message_id, idx) = (?1, ?2, ?3) AND digest = ?4 AND transfer_id = ?5",
    )?
    .execute(params![
        owed.chat_id,
        owed.message_id,
        owed.index,
        owed.digest,
        owed.transfer_id,
        sql_uint(due_ms)?
    ])?;
    Ok(())
}

#[cfg(all(test, feature = "progressive-video"))]
mod tests;
