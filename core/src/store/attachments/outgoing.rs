//! Local upload state and staged ciphertext ownership (docs/guidelines/envelopes.md
//! E2, E3, E10; docs/guidelines/delivery.md D11–D13).

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};

use super::super::{StoreError, read_uint, sql_uint};
use crate::blob::crypto::Sealed;
use crate::codec::b64url;
use crate::content::{Attachment, DocumentMeta};
use crate::media::intake::Completed;

pub(crate) const MIGRATION: &str = "
    CREATE TABLE attachment_gc (transfer_id TEXT PRIMARY KEY NOT NULL, local_path TEXT NOT NULL);
    CREATE TRIGGER attachments_queue_gc AFTER DELETE ON attachments
    WHEN OLD.transfer_id IS NOT NULL AND OLD.local_path IS NOT NULL
    BEGIN
        INSERT INTO attachment_gc (transfer_id, local_path) VALUES (OLD.transfer_id, OLD.local_path);
    END;
    CREATE INDEX attachments_uploading ON attachments (at, chat_id, message_id, idx)
        WHERE state = 'uploading';";

const MAX_ACTIVE: usize = 3;

pub(crate) struct Pending {
    pub chat_id: String,
    pub message_id: String,
    pub index: u32,
    pub transfer_id: String,
    pub staged: PathBuf,
    pub sealed: Sealed,
}

pub(crate) fn insert(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    at: u64,
    items: &[Completed],
    document: Outgoing<'_>,
) -> Result<(), StoreError> {
    let mut statement = conn.prepare_cached(
        "INSERT INTO attachments
            (chat_id, message_id, idx, media_type, name, size, width, height, duration_ms,
             waveform, thumbnail, key, digest, sealed_len, transfer_id, state, local_path, at,
             alt, long_form, mentions, page_count, cover, progressive)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                 ?15, 'uploading', ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)",
    )?;
    let at = sql_uint(at)?;
    let mentions = match document.mentions {
        [] => None,
        named => Some(serde_json::to_string(named).map_err(|_| StoreError::Db)?),
    };
    for (index, item) in items.iter().enumerate() {
        let meta = &item.meta;
        statement.execute(params![
            chat_id,
            message_id,
            u32::try_from(index).map_err(|_| StoreError::Db)?,
            meta.media_type,
            meta.name,
            sql_uint(item.sealed.plain_len)?,
            meta.width,
            meta.height,
            meta.duration_ms,
            meta.waveform,
            meta.thumbnail,
            item.sealed.key,
            item.sealed.digest,
            sql_uint(item.sealed.sealed_len)?,
            item.transfer_id,
            item.staged.path().to_str().ok_or(StoreError::Db)?,
            at,
            meta.alt,
            // The long form and its mentions ride on the first file (E10);
            // the sender's own copy is its source, so it is verified.
            (index == 0 && document.long_form).then_some(2),
            if index == 0 {
                mentions.as_deref()
            } else {
                None
            },
            item.described.pages,
            item.described.cover,
            item.progressive.as_deref(),
        ])?;
    }
    Ok(())
}

pub(crate) fn due(
    conn: &Connection,
    now_ms: u64,
    exclude: &[&str],
    capacity: usize,
) -> Result<Vec<Pending>, StoreError> {
    let limit = capacity.min(MAX_ACTIVE);
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut statement = conn.prepare_cached(
        "SELECT a.chat_id, a.message_id, a.idx, a.transfer_id, a.local_path,
                a.key, a.digest, a.size, a.sealed_len
         FROM attachments a JOIN messages m ON (m.chat_id, m.id) = (a.chat_id, a.message_id)
         JOIN chats c ON c.id = a.chat_id
         WHERE a.state = 'uploading' AND m.mine = 1 AND m.state = 'sending'
           AND NOT m.retracted AND (m.expires_at IS NULL OR m.expires_at > ?1)
           AND c.state = 'active' AND c.can_post AND c.group_id IS NOT NULL AND c.kind != 'own'
           AND NOT EXISTS (SELECT 1 FROM contacts WHERE identity = c.peer_identity
                           AND NOT removed AND (blocked OR reach_suspended))
           AND a.transfer_id NOT IN (SELECT value FROM json_each(?2))
         ORDER BY a.at, a.chat_id, a.message_id, a.idx LIMIT ?3",
    )?;
    let excluded = if exclude.is_empty() {
        None
    } else {
        Some(serde_json::to_string(exclude).map_err(|_| StoreError::Db)?)
    };
    let args = params![
        sql_uint(now_ms)?,
        excluded.as_deref().unwrap_or("[]"),
        limit as u32
    ];
    let rows = statement.query_map(args, |row| {
        Ok(Pending {
            chat_id: row.get(0)?,
            message_id: row.get(1)?,
            index: row.get(2)?,
            transfer_id: row.get(3)?,
            staged: PathBuf::from(row.get::<_, String>(4)?),
            sealed: Sealed {
                key: row.get(5)?,
                digest: row.get(6)?,
                plain_len: read_uint(row, 7)?,
                sealed_len: read_uint(row, 8)?,
            },
        })
    })?;
    rows.collect::<Result<_, _>>().map_err(Into::into)
}

pub(crate) fn applicable(
    conn: &Connection,
    pending: &Pending,
    now_ms: u64,
) -> Result<bool, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM attachments a
         JOIN messages m ON (m.chat_id, m.id) = (a.chat_id, a.message_id)
         JOIN chats c ON c.id = a.chat_id
         WHERE (a.chat_id, a.message_id, a.idx, a.transfer_id) = (?1, ?2, ?3, ?4)
           AND a.state = 'uploading' AND m.mine = 1 AND m.state = 'sending'
           AND NOT m.retracted AND (m.expires_at IS NULL OR m.expires_at > ?5)
           AND c.state = 'active' AND c.can_post AND c.group_id IS NOT NULL AND c.kind != 'own'
           AND NOT EXISTS (SELECT 1 FROM contacts WHERE identity = c.peer_identity
                           AND NOT removed AND (blocked OR reach_suspended)))",
    )?;
    let args = params![
        pending.chat_id,
        pending.message_id,
        pending.index,
        pending.transfer_id,
        sql_uint(now_ms)?,
    ];
    Ok(statement.query_row(args, |row| row.get(0))?)
}

/// Record a result in the same transaction that checked `applicable`.
pub(crate) fn set_sent(
    conn: &Connection,
    pending: &Pending,
    blob: &str,
) -> Result<bool, StoreError> {
    record(conn, pending, "sent", Some(blob))
}

pub(crate) fn set_failed(conn: &Connection, pending: &Pending) -> Result<bool, StoreError> {
    record(conn, pending, "failed", None)
}

fn record(
    conn: &Connection,
    pending: &Pending,
    state: &str,
    blob: Option<&str>,
) -> Result<bool, StoreError> {
    let mut statement = conn.prepare_cached(
        "UPDATE attachments SET state = ?5, blob_id = ?6
         WHERE (chat_id, message_id, idx, transfer_id) = (?1, ?2, ?3, ?4)
           AND state = 'uploading'",
    )?;
    Ok(statement.execute(params![
        pending.chat_id,
        pending.message_id,
        pending.index,
        pending.transfer_id,
        state,
        blob,
    ])? != 0)
}

pub(crate) fn wire(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<Option<Vec<Attachment>>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT blob_id, key, digest, size, media_type, name, width, height,
                duration_ms, waveform, thumbnail, alt, long_form, page_count, cover, progressive
         FROM attachments
         WHERE (chat_id, message_id) = (?1, ?2) AND NOT EXISTS (
             SELECT 1 FROM attachments WHERE (chat_id, message_id) = (?1, ?2)
               AND (state != 'sent' OR blob_id IS NULL))
         ORDER BY idx",
    )?;
    let rows = statement.query_map(params![chat_id, message_id], |row| {
        Ok(Attachment {
            blob_id: row.get(0)?,
            key: b64url(&row.get::<_, [u8; 32]>(1)?),
            digest: b64url(&row.get::<_, [u8; 32]>(2)?),
            size: read_uint(row, 3)?,
            media_type: row.get(4)?,
            name: row.get(5)?,
            width: row.get(6)?,
            height: row.get(7)?,
            duration_ms: row.get(8)?,
            waveform: row.get(9)?,
            thumbnail: row.get(10)?,
            alt: row.get(11)?,
            document: document(
                row.get::<_, Option<u8>>(12)?.is_some_and(|state| state > 0),
                row.get(13)?,
                row.get(14)?,
            ),
            progressive_v1: wire_commitments(row.get(15)?),
        })
    })?;
    let files: Vec<_> = rows.collect::<Result<_, _>>()?;
    Ok((!files.is_empty()).then_some(files))
}

/// Commitments (E12) ride the pointer only in the build that made them.
fn wire_commitments(stored: Option<Vec<u8>>) -> Option<String> {
    stored
        .filter(|_| cfg!(feature = "progressive-video"))
        .map(|bytes| b64url(&bytes))
}

/// A pointer's document meta (E10): its long form, and a PDF's page count
/// and cover; none when it says nothing.
fn document(long_form: bool, pages: Option<u32>, cover: Option<String>) -> Option<DocumentMeta> {
    (long_form || pages.is_some() || cover.is_some()).then(|| DocumentMeta {
        long_form,
        pages: pages.map(u64::from),
        cover,
    })
}

/// What a sender's long form adds to its first file until its pointer is
/// queued (E10).
#[derive(Clone, Copy, Default)]
pub(crate) struct Outgoing<'a> {
    pub long_form: bool,
    pub mentions: &'a [String],
}

/// The resolved members a queued long form names, read once its files are
/// sent.
pub(crate) fn mentions(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<Vec<String>, StoreError> {
    let held: Option<String> = conn
        .prepare_cached(
            "SELECT mentions FROM attachments WHERE (chat_id, message_id, idx) = (?1, ?2, 0)",
        )?
        .query_row(params![chat_id, message_id], |row| row.get(0))
        .optional()?
        .flatten();
    match held {
        Some(json) => serde_json::from_str(&json).map_err(|_| StoreError::Db),
        None => Ok(Vec::new()),
    }
}

pub(crate) fn can_cancel(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<bool, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM messages m
         WHERE (m.chat_id, m.id) = (?1, ?2) AND m.mine = 1 AND NOT m.retracted
           AND m.state IN ('sending', 'failed')
           AND EXISTS (SELECT 1 FROM attachments WHERE (chat_id, message_id) = (?1, ?2)
                       AND transfer_id IS NOT NULL)
           AND NOT EXISTS (SELECT 1 FROM outbox WHERE (chat_id, message_id) = (?1, ?2)
                           AND kind = 'message'))",
    )?;
    Ok(statement.query_row(params![chat_id, message_id], |row| row.get(0))?)
}

pub(crate) fn retry(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<bool, StoreError> {
    let mut statement = conn.prepare_cached(
        "UPDATE attachments SET state = 'uploading'
         WHERE (chat_id, message_id) = (?1, ?2) AND state = 'failed'
           AND transfer_id IS NOT NULL AND local_path IS NOT NULL
           AND EXISTS (SELECT 1 FROM messages WHERE (chat_id, id) = (?1, ?2)
                       AND mine = 1 AND NOT retracted AND state = 'failed')
           AND NOT EXISTS (SELECT 1 FROM outbox WHERE (chat_id, message_id) = (?1, ?2)
                           AND kind = 'message')",
    )?;
    Ok(statement.execute(params![chat_id, message_id])? != 0)
}

pub(crate) fn paths(conn: &Connection) -> Result<Vec<PathBuf>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT local_path FROM attachments WHERE transfer_id IS NOT NULL AND local_path IS NOT NULL",
    )?;
    let rows = statement.query_map([], |row| Ok(PathBuf::from(row.get::<_, String>(0)?)))?;
    rows.collect::<Result<_, _>>().map_err(Into::into)
}

pub(crate) fn garbage_under(
    conn: &Connection,
    dir: &Path,
    limit: usize,
) -> Result<Vec<(String, PathBuf)>, StoreError> {
    garbage_except(conn, dir, &[], limit)
}

pub(super) fn garbage_except(
    conn: &Connection,
    dir: &Path,
    exclude: &[&str],
    limit: usize,
) -> Result<Vec<(String, PathBuf)>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT transfer_id, local_path FROM attachment_gc
         WHERE local_path = ?1 || ?2 || transfer_id || '.sealed'
           AND transfer_id NOT IN (SELECT value FROM json_each(?3))
         ORDER BY rowid LIMIT ?4",
    )?;
    let excluded = if exclude.is_empty() {
        None
    } else {
        Some(serde_json::to_string(exclude).map_err(|_| StoreError::Db)?)
    };
    let rows = statement.query_map(
        params![
            dir.to_str().ok_or(StoreError::Db)?,
            std::path::MAIN_SEPARATOR_STR,
            excluded.as_deref().unwrap_or("[]"),
            i64::try_from(limit).map_err(|_| StoreError::Db)?
        ],
        |row| Ok((row.get(0)?, PathBuf::from(row.get::<_, String>(1)?))),
    )?;
    rows.collect::<Result<_, _>>().map_err(Into::into)
}

pub(crate) fn garbage_done(conn: &Connection, transfer_id: &str) -> Result<(), StoreError> {
    conn.execute(
        "DELETE FROM attachment_gc WHERE transfer_id = ?1",
        [transfer_id],
    )?;
    Ok(())
}

/// Retain the stricter forward policy until the media envelope reaches the outbox.
pub(crate) fn require_no_agents(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<(), StoreError> {
    conn.prepare_cached("INSERT INTO media_without_agents (chat_id, message_id) VALUES (?1, ?2)")?
        .execute(params![chat_id, message_id])?;
    Ok(())
}

/// Consume the media guard in the same transaction that guards the outbox row.
pub(crate) fn take_no_agents(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached("DELETE FROM media_without_agents WHERE (chat_id, message_id) = (?1, ?2)")?
        .execute(params![chat_id, message_id])?
        != 0)
}

#[cfg(test)]
mod tests;
