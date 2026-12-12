//! Ciphertext staged for a commit's Welcome (docs/guidelines/delivery.md
//! D15, D17, D21; docs/guidelines/envelopes.md E2). The commit itself cannot
//! be sent while this row exists. Its MLS state, bytes and upload move together.

use rusqlite::{Connection, OptionalExtension, params};

use super::StoreError;
use crate::blob::upload::Reserved;

pub(crate) struct Pending {
    pub reserved: Reserved,
    pub cipher: Vec<u8>,
}

pub(crate) fn get(conn: &Connection, seq: i64) -> Result<Option<Pending>, StoreError> {
    Ok(conn
        .prepare_cached("SELECT upload_id, blob_id, cipher FROM outbox_trees WHERE seq = ?1")?
        .query_row([seq], |row| {
            Ok(Pending {
                reserved: Reserved {
                    upload_id: row.get(0)?,
                    blob_id: row.get(1)?,
                },
                cipher: row.get(2)?,
            })
        })
        .optional()?)
}

pub(crate) fn is_reservation(
    conn: &Connection,
    seq: i64,
    upload_id: &str,
) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM outbox_trees WHERE seq = ?1 AND upload_id = ?2)",
        params![seq, upload_id],
        |row| row.get(0),
    )?)
}

pub(crate) fn insert(
    conn: &Connection,
    seq: i64,
    reserved: &Reserved,
    cipher: &[u8],
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO outbox_trees (seq, upload_id, blob_id, cipher) VALUES (?1, ?2, ?3, ?4)",
        params![seq, reserved.upload_id, reserved.blob_id, cipher],
    )?;
    Ok(())
}

pub(crate) fn remove(conn: &Connection, seq: i64) -> Result<(), StoreError> {
    conn.execute("DELETE FROM outbox_trees WHERE seq = ?1", [seq])?;
    Ok(())
}
