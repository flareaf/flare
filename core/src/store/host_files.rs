//! Agent file drafts: the sealed file's key and digest and the offset-resume
//! credentials in SQLCipher, the ciphertext alone in a staged file
//! (ARCHITECTURE.md §6; docs/guidelines/envelopes.md E2; delivery.md D11–D13).

mod review;
mod upgrade;

pub(super) use review::REVIEW_POST_MIGRATION;
pub(crate) use review::{announced, retire_post, review_posted, reviewed};
pub(crate) use upgrade::{REBUILD_MIGRATION, sync_dir, upgrade_inline};

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params, types::ValueRef};

use super::{StoreError, sql_uint};
use crate::blob::crypto::Sealed;
use crate::blob::padme::sealed_len;
use crate::blob::upload::Reserved;

pub(super) const MIGRATION: &str = "CREATE TABLE host_files (
    send_id TEXT PRIMARY KEY,
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    room BLOB NOT NULL,
    group_id TEXT NOT NULL,
    agent_key BLOB NOT NULL CHECK (length(agent_key) = 32),
    floor INTEGER NOT NULL,
    ready INTEGER NOT NULL CHECK (ready IN (0, 1)),
    check_at INTEGER NOT NULL DEFAULT 0,
    not_before INTEGER NOT NULL DEFAULT 0 CHECK (not_before >= 0),
    preview TEXT NOT NULL,
    plain_len INTEGER NOT NULL CHECK (plain_len BETWEEN 0 AND 16777216),
    key BLOB NOT NULL CHECK (length(key) = 32),
    digest BLOB NOT NULL CHECK (length(digest) = 32),
    sealed BLOB NOT NULL,
    upload_id TEXT,
    blob_id TEXT,
    CHECK ((upload_id IS NULL) = (blob_id IS NULL)),
    CHECK (ready OR upload_id IS NULL)
) STRICT;
CREATE INDEX host_files_due ON host_files(check_at);
CREATE TABLE host_file_cancels (
    upload_id TEXT PRIMARY KEY,
    retry_at INTEGER NOT NULL DEFAULT 0,
    expires_at INTEGER NOT NULL DEFAULT (unixepoch() + 86400) CHECK (expires_at >= 0)
) STRICT;
CREATE INDEX host_file_cancels_due ON host_file_cancels(retry_at);
CREATE TRIGGER host_files_cancel AFTER DELETE ON host_files WHEN OLD.upload_id IS NOT NULL
BEGIN
    INSERT OR IGNORE INTO host_file_cancels (upload_id) VALUES (OLD.upload_id);
END;";

/// How many drafts may be unsettled at once; the next is refused as busy.
pub(crate) const MAX_UNSETTLED: u64 = 4;

pub(crate) struct Scope {
    pub chat_id: String,
    pub room: Vec<u8>,
    pub group_id: String,
    pub agent_key: [u8; 32],
    pub floor: i64,
}

/// `Review`: the exact file goes to the sponsor's room first. `Held`: it
/// waits for the verdict. `Target`: it goes to the conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Review,
    Held,
    Target,
}

impl Phase {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Review => "review",
            Self::Held => "held",
            Self::Target => "target",
        }
    }

    fn read(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Self> {
        match row.get_ref(index)? {
            ValueRef::Text(b"review") => Ok(Self::Review),
            ValueRef::Text(b"held") => Ok(Self::Held),
            ValueRef::Text(b"target") => Ok(Self::Target),
            value => Err(rusqlite::Error::InvalidColumnType(
                index,
                "phase".into(),
                value.data_type(),
            )),
        }
    }
}

pub(crate) struct Work {
    pub id: String,
    pub scope: Scope,
    pub ready: bool,
    pub phase: Phase,
    pub total: u64,
    pub not_before: u64,
    /// The reservation of this phase's upload: the review copy's while in
    /// review, else the conversation's.
    pub reservation: Option<Reserved>,
}

pub(crate) struct Payload {
    pub preview: String,
    pub sealed: Sealed,
    pub text_format: Option<u8>,
    /// The document meta as its JSON, carried opaquely.
    pub document: Option<String>,
    /// The message the file answers in its conversation.
    pub reply_to: Option<String>,
}

pub(crate) struct Draft<'a> {
    pub phase: Phase,
    pub preview: &'a str,
    pub sealed: &'a Sealed,
    pub text_format: Option<u8>,
    pub document: Option<&'a str>,
    pub reply_to: Option<&'a str>,
}

/// The message a draft answers (agents.md A12): checked when staged, sent
/// in the conversation's pointer only, never in a review copy.
pub(super) const REPLY_MIGRATION: &str = "ALTER TABLE host_files ADD COLUMN reply_to TEXT;";

/// The staged ciphertext of `id`, named by core alone. `None` for an id
/// that could not have been core's own.
pub(crate) fn staged(dir: &Path, id: &str) -> Option<PathBuf> {
    let plain = !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    plain.then(|| dir.join(format!("{id}.sealed")))
}

pub(crate) fn insert(
    conn: &Connection,
    id: &str,
    scope: &Scope,
    draft: &Draft<'_>,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO host_files (send_id, chat_id, room, group_id, agent_key, floor, ready,
                                 preview, plain_len, key, digest, phase, text_format, document,
                                 reply_to)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            id,
            scope.chat_id,
            scope.room,
            scope.group_id,
            scope.agent_key,
            scope.floor,
            draft.phase == Phase::Target,
            draft.preview,
            sql_uint(draft.sealed.plain_len)?,
            draft.sealed.key,
            draft.sealed.digest,
            draft.phase.as_str(),
            draft.text_format,
            draft.document,
            draft.reply_to,
        ],
    )?;
    Ok(())
}

pub(crate) fn count(conn: &Connection) -> Result<u64, StoreError> {
    Ok(conn
        .prepare_cached("SELECT count(*) FROM host_files")?
        .query_row([], |row| row.get::<_, i64>(0))? as u64)
}

/// Every draft's id: the staged files that may stay.
pub(crate) fn ids(conn: &Connection) -> Result<Vec<String>, StoreError> {
    let mut query = conn.prepare_cached("SELECT send_id FROM host_files")?;
    let rows = query.query_map([], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn release(conn: &Connection, id: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE host_files SET ready = 1, phase = 'target', not_before = 0, check_at = 0
         WHERE send_id = ?1 AND phase = 'held'",
        [id],
    )?;
    Ok(())
}

pub(crate) fn discard(conn: &Connection, id: &str) -> Result<(), StoreError> {
    conn.execute("DELETE FROM host_files WHERE send_id = ?1", [id])?;
    Ok(())
}

/// Called with a successful outbox insertion in the same transaction.
pub(crate) fn completed(conn: &Connection, id: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE host_files SET upload_id = NULL, blob_id = NULL WHERE send_id = ?1",
        [id],
    )?;
    discard(conn, id)
}

pub(crate) fn revoke(conn: &Connection) -> Result<(), StoreError> {
    conn.execute("DELETE FROM host_files", [])?;
    Ok(())
}

pub(crate) fn cancel_empty(conn: &Connection, upload_id: &str) -> Result<(), StoreError> {
    conn.execute(
        "INSERT OR IGNORE INTO host_file_cancels (upload_id) VALUES (?1)",
        [upload_id],
    )?;
    Ok(())
}

pub(crate) fn cancel_due(conn: &Connection, now: u64) -> Result<Option<(String, u64)>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT upload_id, expires_at FROM host_file_cancels
             WHERE retry_at <= ?1 ORDER BY retry_at, rowid LIMIT 1",
        )?
        .query_row([sql_uint(now)?], |row| {
            Ok((row.get(0)?, row.get::<_, i64>(1)? as u64))
        })
        .optional()?)
}

pub(crate) fn settle_cancel(
    conn: &Connection,
    upload_id: &str,
    retry_at: Option<u64>,
) -> Result<(), StoreError> {
    if let Some(retry_at) = retry_at {
        conn.execute(
            "UPDATE host_file_cancels SET retry_at = ?2 WHERE upload_id = ?1",
            params![upload_id, sql_uint(retry_at)?],
        )?;
    } else {
        conn.execute(
            "DELETE FROM host_file_cancels WHERE upload_id = ?1",
            [upload_id],
        )?;
    }
    Ok(())
}

pub(crate) fn due(conn: &Connection, now: u64) -> Result<Option<Work>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT send_id, chat_id, room, group_id, agent_key, floor, ready, plain_len,
                    phase, CASE phase WHEN 'review' THEN review_upload_id ELSE upload_id END,
                    CASE phase WHEN 'review' THEN review_blob_id ELSE blob_id END, not_before
             FROM host_files WHERE check_at <= ?1 AND sealed IS NULL
             ORDER BY check_at, rowid LIMIT 1",
        )?
        .query_row([sql_uint(now)?], |row| {
            let reservation = match row.get::<_, Option<String>>(9)? {
                Some(upload_id) => Some(Reserved {
                    upload_id,
                    blob_id: row.get(10)?,
                }),
                None => None,
            };
            Ok(Work {
                id: row.get(0)?,
                scope: Scope {
                    chat_id: row.get(1)?,
                    room: row.get(2)?,
                    group_id: row.get(3)?,
                    agent_key: row.get(4)?,
                    floor: row.get(5)?,
                },
                ready: row.get(6)?,
                total: sealed_len(row.get::<_, i64>(7)? as u64),
                phase: Phase::read(row, 8)?,
                not_before: row.get::<_, i64>(11)? as u64,
                reservation,
            })
        })
        .optional()?)
}

pub(crate) fn defer(
    conn: &Connection,
    work: &Work,
    check_at: u64,
    not_before: u64,
) -> Result<(), StoreError> {
    // A verdict might have released this draft while we were checking it.
    conn.execute(
        "UPDATE host_files SET check_at = ?3, not_before = ?4
         WHERE send_id = ?1 AND ready = ?2 AND phase = ?5",
        params![
            work.id,
            work.ready,
            sql_uint(check_at)?,
            sql_uint(not_before)?,
            work.phase.as_str(),
        ],
    )?;
    Ok(())
}

pub(crate) fn phase(conn: &Connection, id: &str) -> Result<Option<Phase>, StoreError> {
    Ok(conn
        .prepare_cached("SELECT phase FROM host_files WHERE send_id = ?1")?
        .query_row([id], |row| Phase::read(row, 0))
        .optional()?)
}

/// Recheck the approved row against the live room just before enqueueing a pointer.
pub(crate) fn can_finish(
    conn: &Connection,
    id: &str,
    chat: &super::chats::Chat,
    key: &[u8; 32],
    floor: i64,
    blob_id: &str,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT 1 FROM host_files WHERE send_id = ?1 AND chat_id = ?2 AND room = ?3
             AND group_id = ?4 AND agent_key = ?5 AND floor = ?6 AND ready AND blob_id = ?7",
        )?
        .exists(params![
            id,
            chat.id,
            chat.mls_group_id,
            chat.group_id.as_deref(),
            key,
            floor,
            blob_id
        ])?)
}

/// Keep this phase's reservation exactly once, so a retry resumes it.
pub(crate) fn reserved(
    conn: &Connection,
    id: &str,
    phase: Phase,
    reservation: &Reserved,
) -> Result<bool, StoreError> {
    let sql = match phase {
        Phase::Review => {
            "UPDATE host_files SET review_upload_id = ?2, review_blob_id = ?3
             WHERE send_id = ?1 AND phase = 'review' AND review_upload_id IS NULL"
        }
        Phase::Target => {
            "UPDATE host_files SET upload_id = ?2, blob_id = ?3
             WHERE send_id = ?1 AND ready AND upload_id IS NULL"
        }
        Phase::Held => return Ok(false),
    };
    Ok(conn.execute(sql, params![id, reservation.upload_id, reservation.blob_id])? == 1)
}

/// The draft's file metadata; its ciphertext is the staged file alone.
pub(crate) fn payload(conn: &Connection, id: &str) -> Result<Option<Payload>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT preview, plain_len, key, digest, text_format, document, reply_to
             FROM host_files WHERE send_id = ?1 AND sealed IS NULL",
        )?
        .query_row([id], |row| {
            let plain_len = row.get::<_, i64>(1)? as u64;
            Ok(Payload {
                preview: row.get(0)?,
                sealed: Sealed {
                    key: row.get(2)?,
                    digest: row.get(3)?,
                    plain_len,
                    sealed_len: sealed_len(plain_len),
                },
                text_format: row.get(4)?,
                document: row.get(5)?,
                reply_to: row.get(6)?,
            })
        })
        .optional()?)
}

#[cfg(test)]
mod tests;
