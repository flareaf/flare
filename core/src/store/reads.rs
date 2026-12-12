//! Local and sibling read positions, each bounded by the exact row a person
//! saw (ARCHITECTURE.md §1; docs/guidelines/envelopes.md E2;
//! docs/guidelines/app.md F3).

use rusqlite::{Connection, OptionalExtension, params};

use super::{StoreError, sql_uint};
use crate::history::valid_message_id;

pub struct Advance {
    /// The newest user message read through, for account-own sync.
    pub message_id: String,
    /// The newest newly read received message that still has its words, for
    /// public receipts; a retracted one is never named to its sender.
    pub received_id: Option<String>,
}

/// What reading through one row changed.
pub(crate) struct Seen {
    /// The local marker moved, so the unread count may have changed.
    pub moved: bool,
    /// Present only when a received user message was newly covered: the
    /// targets for own sync and a public receipt. Missed calls never are.
    pub advance: Option<Advance>,
}

/// The newest row reading the whole chat covers: a user message or a missed
/// call that is not yet due.
pub(crate) fn newest(
    conn: &Connection,
    chat_id: &str,
    now: u64,
) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT max(rowid) FROM messages
             WHERE chat_id = ?1 AND (expires_at IS NULL OR expires_at > ?2)
               AND (system IS NULL OR json_extract(system, '$.kind') = 'call_missed')",
        )?
        .query_row(params![chat_id, sql_uint(now)?], |row| row.get(0))?)
}

/// Move the local marker monotonically to `ceiling`, never past it, in the
/// caller's transaction. Targets come only from rows between the old marker
/// and the ceiling that are not due at `now`; an archive or already-read
/// position writes nothing. A sibling or sender refuses an id that is not
/// wire-valid, so each target is the newest wire-valid row in the range: a
/// stored odd id is read here, and the valid row before it is announced.
pub(crate) fn through(
    conn: &Connection,
    chat_id: &str,
    ceiling: i64,
    now: u64,
) -> Result<Seen, StoreError> {
    let unchanged = Seen {
        moved: false,
        advance: None,
    };
    let Some(old) = conn
        .prepare_cached("SELECT read_rowid FROM chats WHERE id = ?1 AND read_rowid < ?2")?
        .query_row(params![chat_id, ceiling], |row| row.get::<_, i64>(0))
        .optional()?
    else {
        return Ok(unchanged);
    };
    let mut select = conn.prepare_cached(
        "SELECT id, mine, retracted FROM messages
         WHERE chat_id = ?1 AND rowid > ?2 AND rowid <= ?3 AND system IS NULL
           AND (expires_at IS NULL OR expires_at > ?4)
         ORDER BY rowid DESC",
    )?;
    let mut rows = select.query(params![chat_id, old, ceiling, sql_uint(now)?])?;
    let (mut own, mut received_id, mut covered) = (None, None, false);
    while let Some(row) = rows.next()? {
        let (id, mine, retracted): (String, bool, bool) = (row.get(0)?, row.get(1)?, row.get(2)?);
        covered |= !mine;
        if !valid_message_id(&id) {
            continue;
        }
        if !mine && !retracted && received_id.is_none() {
            received_id = Some(id.clone());
        }
        if own.is_none() {
            own = Some(id);
        }
        if received_id.is_some() {
            break;
        }
    }
    let moved = conn
        .prepare_cached("UPDATE chats SET read_rowid = ?2 WHERE id = ?1 AND read_rowid < ?2")?
        .execute(params![chat_id, ceiling])?
        != 0;
    let advance = match own {
        Some(message_id) if covered => Some(Advance {
            message_id,
            received_id,
        }),
        _ => None,
    };
    Ok(Seen { moved, advance })
}

/// Read the whole chat, as `Core::mark_read` does.
#[cfg(test)]
pub fn advance(conn: &Connection, chat_id: &str) -> Result<Option<Advance>, StoreError> {
    let now = crate::clock::unix_millis();
    match newest(conn, chat_id, now)? {
        Some(ceiling) => Ok(through(conn, chat_id, ceiling, now)?.advance),
        None => Ok(None),
    }
}

/// Apply a sibling's marker only when its exact user message is locally
/// present in this chat and ahead of the current marker.
pub fn mark_read_through(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "UPDATE chats SET read_rowid = m.rowid FROM messages m
             WHERE chats.id = ?1 AND m.chat_id = chats.id AND m.id = ?2
               AND m.system IS NULL AND chats.read_rowid < m.rowid",
        )?
        .execute(params![chat_id, message_id])?
        != 0)
}
