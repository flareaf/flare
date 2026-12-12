//! A Play's demand for an incoming row, kept apart from the download
//! policy's and the person's want (docs/guidelines/app.md F6, F8;
//! delivery.md D13): set while an open Play attempt of that exact copy
//! wants it, cleared when the last one ends, and never touched by a
//! network change or a policy refresh. A loading session starts with
//! none. Only the progressive-video build sets it; every build reads it.

use rusqlite::Connection;
#[cfg(feature = "progressive-video")]
use rusqlite::{OptionalExtension, params};

use super::super::StoreError;
#[cfg(feature = "progressive-video")]
use super::super::sql_uint;
#[cfg(feature = "progressive-video")]
use super::incoming::visible;

pub(crate) const MIGRATION: &str = "ALTER TABLE attachments ADD COLUMN play_demand INTEGER NOT NULL
     DEFAULT 0 CHECK (play_demand IN (0, 1));";

#[cfg(feature = "progressive-video")]
/// The exact row a demand names: its coordinates and pointer digest.
pub(crate) struct Copy<'a> {
    pub chat_id: &'a str,
    pub message_id: &'a str,
    pub index: u32,
    pub digest: &'a [u8; 32],
}

#[cfg(feature = "progressive-video")]
/// Demand the copy if a Play can fetch it now: `None` when it cannot,
/// else whether its view changes (nothing wanted it before).
pub(crate) fn raise(
    conn: &Connection,
    copy: &Copy<'_>,
    now_ms: u64,
) -> Result<Option<bool>, StoreError> {
    let changes: Option<bool> = conn
        .prepare_cached(concat!(
            "SELECT a.play_demand = 0 AND a.wanted = 0 FROM attachments a
             WHERE (a.chat_id, a.message_id, a.idx) = (?2, ?3, ?4) AND a.digest = ?5
               AND a.blob_id IS NOT NULL AND a.state IN ('remote', 'downloading') AND ",
            visible!(),
        ))?
        .query_row(
            params![
                sql_uint(now_ms)?,
                copy.chat_id,
                copy.message_id,
                copy.index,
                copy.digest
            ],
            |row| row.get(0),
        )
        .optional()?;
    if changes.is_some() {
        set(conn, copy, 1)?;
    }
    Ok(changes)
}

#[cfg(feature = "progressive-video")]
/// Clear the copy's demand: whether a visible view changes with it.
pub(crate) fn lower(conn: &Connection, copy: &Copy<'_>, now_ms: u64) -> Result<bool, StoreError> {
    let changes: Option<bool> = conn
        .prepare_cached(concat!(
            "SELECT a.wanted = 0 AND a.state IN ('remote', 'downloading') AND ",
            visible!(),
            " FROM attachments a WHERE (a.chat_id, a.message_id, a.idx) = (?2, ?3, ?4)
               AND a.digest = ?5 AND a.play_demand = 1"
        ))?
        .query_row(
            params![
                sql_uint(now_ms)?,
                copy.chat_id,
                copy.message_id,
                copy.index,
                copy.digest
            ],
            |row| row.get(0),
        )
        .optional()?;
    if changes.is_some() {
        set(conn, copy, 0)?;
    }
    Ok(changes.unwrap_or(false))
}

/// No Play survives its session: a loading one demands nothing.
pub(crate) fn reset(conn: &Connection) -> Result<(), StoreError> {
    conn.prepare_cached("UPDATE attachments SET play_demand = 0 WHERE play_demand = 1")?
        .execute([])?;
    Ok(())
}

#[cfg(feature = "progressive-video")]
fn set(conn: &Connection, copy: &Copy<'_>, demand: i64) -> Result<(), StoreError> {
    conn.prepare_cached(
        "UPDATE attachments SET play_demand = ?5
         WHERE (chat_id, message_id, idx) = (?1, ?2, ?3) AND digest = ?4",
    )?
    .execute(params![
        copy.chat_id,
        copy.message_id,
        copy.index,
        copy.digest,
        demand
    ])?;
    Ok(())
}
