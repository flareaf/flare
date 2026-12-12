//! What an owner holds in blobs, and the end of them all
//! (docs/guidelines/delivery.md D13): the declared sizes of a group's
//! blobs not yet ended, uploading or complete, read through
//! `blobs_by_owner` (0022), and the one statement that ends an owner's
//! blobs at once.

use std::sync::PoisonError;

use rusqlite::{Connection, Transaction, params};

use crate::store::{SqliteStore, StoreResult};

/// The bytes `owner`'s blobs not ended at `now` hold by their declared
/// sizes, and when the oldest of them ends.
pub(super) fn held_tx(
    tx: &Transaction<'_>,
    owner: &str,
    now: i64,
) -> StoreResult<(i64, Option<i64>)> {
    // `state <> 'gone'` as the partial index states it, so it is used.
    let sql = "SELECT COALESCE(SUM(size), 0), MIN(expires_at) FROM blobs \
               WHERE owner = ?1 AND state <> 'gone' \
               AND (expires_at IS NULL OR expires_at > ?2)";
    Ok(tx.query_row(sql, params![owner, now], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?)
}

/// Ends every blob of `owner` not ended yet at `now`, uploading or
/// complete, with an end or without: the sweeper deletes their bytes on its
/// next pass. Returns how many it ended.
pub(crate) fn end_owner(conn: &Connection, owner: &str, now: i64) -> StoreResult<usize> {
    let sql = "UPDATE blobs SET expires_at = ?2 WHERE owner = ?1 AND state <> 'gone' \
               AND (expires_at IS NULL OR expires_at > ?2)";
    Ok(conn.execute(sql, params![owner, now])?)
}

impl SqliteStore {
    /// `end_owner` on its own. It blocks: the operator's `blobs end` calls
    /// it with no server running.
    pub fn blobs_end(&self, owner: &str, now: i64) -> StoreResult<usize> {
        let conn = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        end_owner(&conn, owner, now)
    }
}
