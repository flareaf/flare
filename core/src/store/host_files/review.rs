//! A held file's review copy, then its announcement, are posted to its
//! sponsor before the hold is live: the draft keeps the outbox entry it
//! waits on until it settles (ARCHITECTURE.md §6;
//! docs/guidelines/envelopes.md E2; delivery.md D17).

use rusqlite::{Connection, OptionalExtension, params};

use crate::store::StoreError;

pub(in crate::store) const REVIEW_POST_MIGRATION: &str =
    "ALTER TABLE host_files ADD COLUMN review_seq INTEGER;
ALTER TABLE host_files ADD COLUMN review_post TEXT
    CHECK ((review_post IS NULL) = (review_seq IS NULL)
           AND (review_post IS NULL OR review_post IN ('copy', 'hold')));";

/// Called with the review copy's enqueue, as outbox entry `seq`, in the
/// same transaction: the finished review upload is no longer the draft's
/// to cancel, and the hold waits for that entry to settle.
pub(crate) fn reviewed(
    conn: &Connection,
    id: &str,
    blob_id: &str,
    seq: i64,
) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE host_files SET phase = 'held', review_upload_id = NULL, review_blob_id = NULL,
                               check_at = 0, not_before = 0, review_seq = ?3,
                               review_post = 'copy'
         WHERE send_id = ?1 AND phase = 'review' AND review_blob_id = ?2",
        params![id, blob_id, seq],
    )? == 1)
}

/// Called with the announcement's enqueue, as outbox entry `seq`.
pub(crate) fn announced(conn: &Connection, id: &str, seq: i64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE host_files SET review_seq = ?2, review_post = 'hold' WHERE send_id = ?1",
        params![id, seq],
    )?;
    Ok(())
}

/// The draft whose review copy (`true`) or announcement (`false`) was
/// outbox entry `seq`, which just settled; it no longer waits for it.
pub(crate) fn review_posted(
    conn: &Connection,
    seq: i64,
) -> Result<Option<(String, bool)>, StoreError> {
    let found: Option<(String, bool)> = conn
        .prepare_cached(
            "SELECT send_id, review_post = 'copy' FROM host_files WHERE review_seq = ?1",
        )?
        .query_row([seq], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    if let Some((id, _)) = &found {
        conn.execute(
            "UPDATE host_files SET review_seq = NULL, review_post = NULL WHERE send_id = ?1",
            [id],
        )?;
    }
    Ok(found)
}

/// A send that ends unsent: the post its draft still waits on is not sent.
pub(crate) fn retire_post(conn: &Connection, id: &str) -> Result<(), StoreError> {
    conn.prepare_cached(
        "UPDATE outbox SET failed = 1
         WHERE seq = (SELECT review_seq FROM host_files WHERE send_id = ?1)",
    )?
    .execute([id])?;
    Ok(())
}
