//! Pending blob uploads: the staging path, reservation and file key are
//! held in the encrypted store (docs/guidelines/envelopes.md E2;
//! docs/guidelines/delivery.md D12).

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};

use super::StoreError;
use crate::blob::crypto::Sealed;
use crate::blob::upload::Reserved;

pub(crate) struct Row {
    pub chat_id: String,
    pub path: PathBuf,
    pub sealed: Sealed,
    pub reservation: Option<Reserved>,
}

pub(crate) fn insert(
    conn: &Connection,
    transfer_id: &str,
    chat_id: &str,
    path: &Path,
    sealed: &Sealed,
    created_at: u64,
) -> Result<(), StoreError> {
    let path = path.to_str().ok_or(StoreError::Db)?;
    let integer = |value| i64::try_from(value).map_err(|_| StoreError::Db);
    conn.execute(
        "INSERT INTO uploads
            (transfer_id, chat_id, path, file_key, digest, plain_len, sealed_len, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            transfer_id,
            chat_id,
            path,
            sealed.key.as_slice(),
            sealed.digest.as_slice(),
            integer(sealed.plain_len)?,
            integer(sealed.sealed_len)?,
            integer(created_at)?,
        ],
    )?;
    Ok(())
}

pub(crate) fn reserved(
    conn: &Connection,
    transfer_id: &str,
    upload_id: &str,
    blob_id: &str,
) -> Result<(), StoreError> {
    let updated = conn.execute(
        "UPDATE uploads SET upload_id = ?2, blob_id = ?3 WHERE transfer_id = ?1",
        params![transfer_id, upload_id, blob_id],
    )?;
    if updated != 1 {
        return Err(StoreError::Db);
    }
    Ok(())
}

pub(crate) fn get(conn: &Connection, transfer_id: &str) -> Result<Option<Row>, StoreError> {
    let row = conn
        .query_row(
            "SELECT chat_id, path, file_key, digest, plain_len, sealed_len, upload_id, blob_id
             FROM uploads WHERE transfer_id = ?1",
            [transfer_id],
            |row| {
                let upload_id = row.get::<_, Option<String>>(6)?;
                let blob_id = row.get::<_, Option<String>>(7)?;
                Ok(Row {
                    chat_id: row.get(0)?,
                    path: PathBuf::from(row.get::<_, String>(1)?),
                    sealed: Sealed {
                        key: row.get(2)?,
                        digest: row.get(3)?,
                        plain_len: length(row, 4)?,
                        sealed_len: length(row, 5)?,
                    },
                    reservation: upload_id
                        .zip(blob_id)
                        .map(|(upload_id, blob_id)| Reserved { upload_id, blob_id }),
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn length(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value = row.get::<_, i64>(index)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

pub(crate) fn remove(conn: &Connection, transfer_id: &str) -> Result<(), StoreError> {
    conn.execute("DELETE FROM uploads WHERE transfer_id = ?1", [transfer_id])?;
    Ok(())
}
