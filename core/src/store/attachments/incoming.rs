//! Durable, relay-backed attachment state (docs/guidelines/envelopes.md E2;
//! docs/guidelines/delivery.md D12–D13; wireframes 9.3, 9.8).

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::super::{StoreError, read_uint, sql_uint};
use super::{file, state, state_name};
use crate::MediaMeta;
use crate::agents::host::HostFile;
use crate::blob::BlobRef;
use crate::outcome::AttachmentState;

pub(crate) const MIGRATION: &str = "
    ALTER TABLE attachments ADD COLUMN wanted INTEGER NOT NULL DEFAULT 0 CHECK (wanted BETWEEN 0 AND 2);
    CREATE UNIQUE INDEX attachment_transfers ON attachments (transfer_id) WHERE transfer_id IS NOT NULL;
    CREATE INDEX attachments_downloading ON attachments (at, chat_id, message_id, idx)
        WHERE state IN ('remote', 'downloading') AND wanted > 0;
    CREATE TABLE media_without_agents (
        chat_id TEXT NOT NULL, message_id TEXT NOT NULL,
        PRIMARY KEY (chat_id, message_id),
        FOREIGN KEY (chat_id, message_id) REFERENCES messages (chat_id, id) ON DELETE CASCADE
    ) STRICT, WITHOUT ROWID;
    CREATE TRIGGER attachments_replaced_queue_gc AFTER UPDATE OF transfer_id, local_path ON attachments
    WHEN OLD.transfer_id IS NOT NULL AND OLD.local_path IS NOT NULL
        AND (OLD.transfer_id IS NOT NEW.transfer_id OR OLD.local_path IS NOT NEW.local_path)
    BEGIN
        INSERT INTO attachment_gc (transfer_id, local_path) VALUES (OLD.transfer_id, OLD.local_path);
    END;
    UPDATE attachments SET state = 'cached'
    WHERE state = 'sent' AND blob_id IS NOT NULL AND local_path IS NOT NULL AND transfer_id IS NOT NULL
      AND EXISTS (SELECT 1 FROM messages m WHERE (m.chat_id, m.id) = (attachments.chat_id, attachments.message_id)
                  AND m.mine AND m.state = 'sent' AND m.system IS NULL AND NOT m.retracted);";

pub(crate) struct File {
    pub chat_id: String,
    pub message_id: String,
    pub index: u32,
    pub transfer_id: Option<String>,
    pub path: Option<PathBuf>,
    pub blob: BlobRef,
    pub state: AttachmentState,
    pub wanted: i64,
    pub meta: MediaMeta,
}

// Both workers and readers exclude internal and erased rows before inspecting their metadata.
macro_rules! visible {
    () => {
        "EXISTS (SELECT 1 FROM messages m JOIN chats c ON c.id = m.chat_id
                 WHERE (m.chat_id, m.id) = (a.chat_id, a.message_id)
                   AND c.kind != 'own' AND c.state != 'superseded'
                   AND c.group_id IS NOT NULL
                   AND m.system IS NULL AND NOT m.retracted
                   AND (m.expires_at IS NULL OR m.expires_at > ?1))"
    };
}
pub(crate) use visible;

macro_rules! select_files {
    ($tail:literal) => {
        concat!(
            "SELECT a.chat_id, a.message_id, a.idx, a.transfer_id, a.local_path, a.blob_id,
                    a.key, a.digest, a.state, a.wanted, a.media_type, a.name, a.size, a.width,
                    a.height, a.duration_ms, a.waveform, a.thumbnail, a.alt
             FROM attachments a WHERE ",
            visible!(),
            " AND ",
            $tail
        )
    };
}

pub(crate) fn get(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    index: u32,
    now_ms: u64,
) -> Result<Option<File>, StoreError> {
    Ok(conn
        .prepare_cached(select_files!(
            "(a.chat_id, a.message_id, a.idx) = (?2, ?3, ?4)
             AND (a.blob_id IS NOT NULL OR a.state = 'cached')"
        ))?
        .query_row(
            params![sql_uint(now_ms)?, chat_id, message_id, index],
            from_row,
        )
        .optional()?)
}

pub(crate) fn unavailable(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    index: u32,
    now_ms: u64,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(concat!(
            "SELECT 1 FROM attachments a WHERE (a.chat_id, a.message_id, a.idx) = (?2, ?3, ?4)
             AND a.state = 'gone' AND a.blob_id IS NULL AND ",
            visible!(),
        ))?
        .exists(params![sql_uint(now_ms)?, chat_id, message_id, index])?)
}

pub(crate) fn due(
    conn: &Connection,
    now_ms: u64,
    exclude: &[&str],
    limit: usize,
) -> Result<Vec<File>, StoreError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached(select_files!(
        "a.blob_id IS NOT NULL AND a.state IN ('remote', 'downloading')
         AND (a.wanted > 0 OR a.play_demand > 0)
         AND (a.transfer_id IS NULL OR a.transfer_id NOT IN (SELECT value FROM json_each(?2)))
         ORDER BY a.at, a.chat_id, a.message_id, a.idx LIMIT ?3"
    ))?;
    let exclude = exclusion(exclude)?;
    let rows = stmt.query_map(
        params![
            sql_uint(now_ms)?,
            exclude.as_deref().unwrap_or("[]"),
            limit_sql(limit)?
        ],
        from_row,
    )?;
    rows.collect::<Result<_, _>>().map_err(Into::into)
}

fn from_row(row: &Row<'_>) -> rusqlite::Result<File> {
    let size = read_uint(row, 12)?;
    Ok(File {
        chat_id: row.get(0)?,
        message_id: row.get(1)?,
        index: row.get(2)?,
        transfer_id: row.get(3)?,
        path: row.get::<_, Option<String>>(4)?.map(PathBuf::from),
        blob: BlobRef {
            // A cache-only copy has no relay route; workers only read `due`.
            blob_id: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            key: row.get(6)?,
            digest: Some(row.get(7)?),
            plain_len: size,
        },
        state: state(row.get_ref(8)?)?,
        wanted: row.get(9)?,
        meta: MediaMeta {
            media_type: row.get(10)?,
            name: row.get(11)?,
            size,
            width: row.get(13)?,
            height: row.get(14)?,
            duration_ms: row.get(15)?,
            waveform: row.get(16)?,
            thumbnail: row.get(17)?,
            alt: row.get(18)?,
        },
    })
}

/// Keeps both the partial and final names owned by the row before network I/O.
pub(crate) fn bind(
    conn: &Connection,
    file: &File,
    transfer: &str,
    path: &Path,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "UPDATE attachments SET state = 'downloading', transfer_id = ?8, local_path = ?9
         WHERE (chat_id, message_id, idx, state) = (?1, ?2, ?3, ?4)
           AND transfer_id IS ?5 AND local_path IS ?6 AND digest = ?7
           AND (wanted > 0 OR play_demand > 0) AND state IN ('remote', 'downloading')
           AND (transfer_id IS NULL OR transfer_id = ?8)
           AND (local_path IS NULL OR local_path = ?9)",
        )?
        .execute(params![
            file.chat_id,
            file.message_id,
            file.index,
            state_name(file.state),
            file.transfer_id,
            path_text(file.path.as_deref())?,
            file.blob.digest,
            transfer,
            path.to_str().ok_or(StoreError::Db)?
        ])?
        != 0)
}

pub(crate) fn applicable(conn: &Connection, file: &File, now_ms: u64) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(concat!(
            "SELECT 1 FROM attachments a WHERE ",
            visible!(),
            " AND (a.chat_id, a.message_id, a.idx, a.state) = (?2, ?3, ?4, ?5)
          AND a.transfer_id = ?6 AND a.local_path = ?7 AND a.digest = ?8
          AND (a.wanted > 0 OR a.play_demand > 0)"
        ))?
        .exists(params![
            sql_uint(now_ms)?,
            file.chat_id,
            file.message_id,
            file.index,
            state_name(file.state),
            file.transfer_id,
            path_text(file.path.as_deref())?,
            file.blob.digest
        ])?)
}

/// Settle the exact bound job. `None` leaves a newer explicit tap intact.
pub(crate) fn set_state(
    conn: &Connection,
    file: &File,
    state: AttachmentState,
    wanted: Option<i64>,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "UPDATE attachments SET state = ?8, wanted = coalesce(?9, wanted)
         WHERE (chat_id, message_id, idx, state) = (?1, ?2, ?3, ?4)
           AND transfer_id = ?5 AND local_path = ?6 AND digest = ?7",
        )?
        .execute(params![
            file.chat_id,
            file.message_id,
            file.index,
            state_name(file.state),
            file.transfer_id,
            path_text(file.path.as_deref())?,
            file.blob.digest,
            state_name(state),
            wanted
        ])?
        != 0)
}

/// A cached file is requested again only when its local copy went missing.
/// Retire that ownership so sender staging never becomes a download destination.
pub(crate) fn want(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    index: u32,
    now_ms: u64,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(concat!(
            "UPDATE attachments AS a SET wanted = 2,
            transfer_id = CASE WHEN state = 'cached' THEN NULL ELSE transfer_id END,
            local_path = CASE WHEN state = 'cached' THEN NULL ELSE local_path END,
            state = CASE WHEN state IN ('failed', 'cached') THEN 'remote' ELSE state END
         WHERE (a.chat_id, a.message_id, a.idx) = (?2, ?3, ?4) AND a.blob_id IS NOT NULL
           AND a.state IN ('remote', 'downloading', 'failed', 'cached') AND ",
            visible!(),
        ))?
        .execute(params![sql_uint(now_ms)?, chat_id, message_id, index])?
        != 0)
}

pub(crate) fn adopt_sent(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<(), StoreError> {
    conn.prepare_cached(
        "UPDATE attachments SET state = 'cached' WHERE (chat_id, message_id) = (?1, ?2)
           AND state = 'sent' AND blob_id IS NOT NULL AND transfer_id IS NOT NULL AND local_path IS NOT NULL",
    )?.execute(params![chat_id, message_id])?;
    Ok(())
}

pub(crate) fn source_is_current(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    index: u32,
    digest: &[u8; 32],
    now_ms: u64,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(concat!(
            "SELECT 1 FROM attachments a WHERE (a.chat_id, a.message_id, a.idx) = (?2, ?3, ?4)
           AND a.state = 'cached' AND a.transfer_id IS NOT NULL AND a.local_path IS NOT NULL
           AND a.digest = ?5 AND ",
            visible!(),
        ))?
        .exists(params![
            sql_uint(now_ms)?,
            chat_id,
            message_id,
            index,
            digest
        ])?)
}

pub(super) fn host_file(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    index: u32,
) -> Result<Option<(HostFile, BlobRef)>, StoreError> {
    Ok(conn
        .prepare_cached(concat!(
            "SELECT ",
            super::host_cols!(),
            ", a.blob_id, a.key, a.digest FROM attachments a
         WHERE (a.chat_id, a.message_id, a.idx) = (?2, ?3, ?4) AND a.blob_id IS NOT NULL
           AND a.state IN ('remote', 'downloading', 'cached') AND ",
            visible!(),
        ))?
        .query_row(
            params![
                sql_uint(crate::clock::unix_millis())?,
                chat_id,
                message_id,
                index
            ],
            |row| {
                let info = file(row)?;
                let blob = BlobRef {
                    blob_id: row.get(10)?,
                    digest: Some(row.get(12)?),
                    key: row.get(11)?,
                    plain_len: info.size,
                };
                Ok((info, blob))
            },
        )
        .optional()?)
}

pub(crate) use super::outgoing::paths as named_paths;

pub(crate) fn garbage(
    conn: &Connection,
    dir: &Path,
    exclude: &[&str],
    limit: usize,
) -> Result<Vec<(String, PathBuf)>, StoreError> {
    super::outgoing::garbage_except(conn, dir, exclude, limit)
}

fn path_text(path: Option<&Path>) -> Result<Option<&str>, StoreError> {
    path.map(|path| path.to_str().ok_or(StoreError::Db))
        .transpose()
}

fn exclusion(exclude: &[&str]) -> Result<Option<String>, StoreError> {
    (!exclude.is_empty())
        .then(|| serde_json::to_string(exclude).map_err(|_| StoreError::Db))
        .transpose()
}

fn limit_sql(limit: usize) -> Result<i64, StoreError> {
    i64::try_from(limit).map_err(|_| StoreError::Db)
}

#[cfg(test)]
mod tests;
