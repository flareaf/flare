//! Indexed reads of the encrypted timeline and its sidecar presence, a page
//! or a bounded window at a time (E2, F3).

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::{Cursor, Message, State, Stored};
use crate::store::{StoreError, read_optional_uint, sql_uint};

macro_rules! timeline {
    ($tail:literal) => {
        concat!(
            "SELECT m.rowid, m.id, m.mine, m.text, m.at, m.state, m.system, m.sender, m.reply_to,
                    m.forwarded, m.edited_at, m.edit_event, m.retracted, m.expires_at, m.mentions_me,
                    CASE WHEN m.system IS NULL AND m.retracted = 0 THEN EXISTS (
                        SELECT 1 FROM attachments a WHERE a.chat_id = m.chat_id AND a.message_id = m.id
                    ) ELSE 0 END,
                    CASE WHEN m.system IS NULL AND m.retracted = 0 THEN EXISTS (
                        SELECT 1 FROM cards a WHERE a.chat_id = m.chat_id AND a.message_id = m.id
                    ) ELSE 0 END,
                    ", crate::store::messages::bound_format!(), ", m.text_version
             FROM messages m WHERE ", $tail
        )
    };
}

pub fn get(conn: &Connection, chat_id: &str, id: &str) -> Result<Option<Stored>, StoreError> {
    Ok(conn
        .query_row(
            timeline!("m.chat_id = ?1 AND m.id = ?2"),
            params![chat_id, id],
            stored_row,
        )
        .optional()?
        .flatten())
}

/// Up to `limit` visible rows before `before`, in arrival order, and whether
/// older visible rows remain. Unknown system lines never become empty bubbles.
pub fn page(
    conn: &Connection,
    chat_id: &str,
    before: Option<Cursor>,
    limit: u32,
) -> Result<(Vec<Stored>, bool), StoreError> {
    let Cursor(before) = before.unwrap_or(Cursor(i64::MAX));
    let mut statement = conn.prepare_cached(timeline!(
        "m.chat_id = ?1 AND m.rowid < ?2 ORDER BY m.rowid DESC"
    ))?;
    let rows = statement.query_map(params![chat_id, before], stored_row)?;
    let (mut page, more) = take(rows, limit as usize)?;
    page.reverse();
    Ok((page, more))
}

/// Up to `limit` decodable rows, nearest first, and whether one more lies
/// beyond them. Stops reading at the first row past the limit.
fn take(
    rows: impl Iterator<Item = rusqlite::Result<Option<Stored>>>,
    limit: usize,
) -> Result<(Vec<Stored>, bool), StoreError> {
    let mut taken = Vec::new();
    for row in rows {
        if let Some(stored) = row? {
            if taken.len() == limit {
                return Ok((taken, true));
            }
            taken.push(stored);
        }
    }
    Ok((taken, false))
}

/// Where a bounded window sits: the newest rows, both sides of an exact
/// pivot, or one side of an opaque cursor (exclusive).
#[derive(Clone, Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "One seek is built per window; the pivot moves into it without another allocation."
)]
pub enum Seek {
    Latest,
    Around(Stored),
    Before(Cursor),
    After(Cursor),
}

/// A contiguous run of visible rows, oldest first, with a cursor on each
/// edge only where another visible row lies beyond it.
#[derive(Clone, Debug)]
pub struct Slice {
    pub rows: Vec<Stored>,
    pub older: Option<Cursor>,
    pub newer: Option<Cursor>,
}

/// Visible means present, decodable and not yet due at `now`, whether or not
/// the sweeper has run. Each side is an indexed seek from an exclusive rowid,
/// so a deleted cursor row neither repeats nor skips its neighbours.
pub fn window(
    conn: &Connection,
    chat_id: &str,
    seek: Seek,
    limit: u32,
    now: u64,
) -> Result<Slice, StoreError> {
    let now = sql_uint(now)?;
    let limit = limit.max(1) as usize;
    let side =
        |older: bool, from: i64, limit: usize| seek_side(conn, chat_id, older, from, limit, now);
    let beyond = |older: bool, from: i64| -> Result<Option<Cursor>, StoreError> {
        Ok(side(older, from, 0)?.1.then_some(Cursor(from)))
    };
    let (rows, older, newer) = match seek {
        Seek::Latest => {
            let (mut rows, more) = side(true, i64::MAX, limit)?;
            rows.reverse();
            let older = more.then(|| edge(&rows, true)).flatten();
            (rows, older, None)
        }
        Seek::Before(Cursor(from)) => {
            let (mut rows, more) = side(true, from, limit)?;
            rows.reverse();
            let older = more.then(|| edge(&rows, true)).flatten();
            let upper = rows.last().map_or(from.saturating_sub(1), |row| row.rowid);
            (rows, older, beyond(false, upper)?)
        }
        Seek::After(Cursor(from)) => {
            let (rows, more) = side(false, from, limit)?;
            let newer = more.then(|| edge(&rows, false)).flatten();
            let lower = rows.first().map_or(from.saturating_add(1), |row| row.rowid);
            (rows, beyond(true, lower)?, newer)
        }
        Seek::Around(pivot) => {
            // Each side reads its quota and one look-ahead row; a side is
            // extended only by what the other could not fill.
            let room = limit - 1;
            let (older_quota, newer_quota) = (room / 2, room - room / 2);
            let (mut before, mut more_before) = side(true, pivot.rowid, older_quota)?;
            let (mut after, mut more_after) = side(false, pivot.rowid, newer_quota)?;
            if before.len() < older_quota && more_after {
                let from = after.last().map_or(pivot.rowid, |row| row.rowid);
                let (mut extra, more) = side(false, from, older_quota - before.len())?;
                after.append(&mut extra);
                more_after = more;
            } else if after.len() < newer_quota && more_before {
                let from = before.last().map_or(pivot.rowid, |row| row.rowid);
                let (mut extra, more) = side(true, from, newer_quota - after.len())?;
                before.append(&mut extra);
                more_before = more;
            }
            before.reverse();
            before.push(pivot);
            before.append(&mut after);
            let older = more_before.then(|| edge(&before, true)).flatten();
            let newer = more_after.then(|| edge(&before, false)).flatten();
            (before, older, newer)
        }
    };
    Ok(Slice { rows, older, newer })
}

fn edge(rows: &[Stored], older: bool) -> Option<Cursor> {
    if older { rows.first() } else { rows.last() }.map(Cursor::of)
}

fn seek_side(
    conn: &Connection,
    chat_id: &str,
    older: bool,
    from: i64,
    limit: usize,
    now: i64,
) -> Result<(Vec<Stored>, bool), StoreError> {
    let mut statement = if older {
        conn.prepare_cached(timeline!(
            "m.chat_id = ?1 AND m.rowid < ?2 AND (m.expires_at IS NULL OR m.expires_at > ?3)
             ORDER BY m.rowid DESC"
        ))?
    } else {
        conn.prepare_cached(timeline!(
            "m.chat_id = ?1 AND m.rowid > ?2 AND (m.expires_at IS NULL OR m.expires_at > ?3)
             ORDER BY m.rowid ASC"
        ))?
    };
    let rows = statement.query_map(params![chat_id, from, now], stored_row)?;
    take(rows, limit)
}

/// The exact row `id` in this chat while it is visible at `now`.
pub fn visible(
    conn: &Connection,
    chat_id: &str,
    id: &str,
    now: u64,
) -> Result<Option<Stored>, StoreError> {
    Ok(conn
        .prepare_cached(timeline!(
            "m.chat_id = ?1 AND m.id = ?2 AND (m.expires_at IS NULL OR m.expires_at > ?3)"
        ))?
        .query_row(params![chat_id, id, sql_uint(now)?], stored_row)
        .optional()?
        .flatten())
}

/// The row at exactly this cursor's position while it is visible at `now`:
/// a row that has moved since the cursor was issued is not there.
pub fn visible_at(
    conn: &Connection,
    chat_id: &str,
    at: Cursor,
    now: u64,
) -> Result<Option<Stored>, StoreError> {
    Ok(conn
        .prepare_cached(timeline!(
            "m.chat_id = ?1 AND m.rowid = ?2 AND (m.expires_at IS NULL OR m.expires_at > ?3)"
        ))?
        .query_row(params![chat_id, at.0, sql_uint(now)?], stored_row)
        .optional()?
        .flatten())
}

/// Past this cursor lies only what arrives after the snapshot it was read in.
pub fn tail(conn: &Connection, chat_id: &str) -> Result<Option<Cursor>, StoreError> {
    Ok(conn
        .prepare_cached("SELECT max(rowid) FROM messages WHERE chat_id = ?1")?
        .query_row([chat_id], |row| row.get::<_, Option<i64>>(0))?
        .map(Cursor))
}

/// The newest sent user messages newly covered by a receipt, in arrival order.
pub(crate) fn newly_read(
    conn: &Connection,
    chat_id: &str,
    after: i64,
    through: i64,
) -> Result<Vec<Stored>, StoreError> {
    let mut statement = conn.prepare_cached(timeline!(
        "m.chat_id = ?1 AND m.rowid > ?2 AND m.rowid <= ?3
                   AND m.mine = 1 AND m.state = 'sent' AND m.system IS NULL AND m.retracted = 0
                   ORDER BY m.rowid DESC LIMIT 50"
    ))?;
    let rows = statement.query_map(params![chat_id, after, through], stored_row)?;
    let mut read = Vec::new();
    for row in rows {
        read.extend(row?);
    }
    read.reverse();
    Ok(read)
}

fn stored_row(row: &Row<'_>) -> rusqlite::Result<Option<Stored>> {
    let system = match row.get::<_, Option<String>>(6)? {
        Some(json) => match serde_json::from_str(&json) {
            Ok(system) => Some(system),
            Err(_) => return Ok(None),
        },
        None => None,
    };
    let state: String = row.get(5)?;
    Ok(Some(Stored {
        rowid: row.get(0)?,
        has_attachments: row.get(15)?,
        has_card: row.get(16)?,
        text_format: row.get(17)?,
        text_version: row.get(18)?,
        message: Message {
            id: row.get(1)?,
            mine: row.get(2)?,
            text: row.get(3)?,
            at: row.get::<_, i64>(4)? as u64,
            state: State::parse(&state),
            system,
            sender: row.get(7)?,
            reply_to: row.get(8)?,
            forwarded: row.get(9)?,
            edited_at: read_optional_uint(row, 10)?,
            edit_event: row.get(11)?,
            retracted: row.get(12)?,
            expires_at: read_optional_uint(row, 13)?,
            mentions_me: row.get(14)?,
        },
    }))
}
