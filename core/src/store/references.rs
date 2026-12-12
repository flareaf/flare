//! Private saves and shared pins as exact (chat, message) references, never
//! a copy of what they point at (ARCHITECTURE.md §1, D10;
//! docs/guidelines/envelopes.md E1, E2; docs/guidelines/app.md F3). Both
//! cascade with their message, so forgetting and expiry win. A save never
//! leaves this device; the accepted pin state keeps only the newest
//! authenticated action per message, an unpin included, so an older one
//! cannot revive it. This device's own actions in flight wait in `sends`.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, params};

use super::{StoreError, read_uint, sql_uint};

mod sends;
pub(crate) use sends::{
    before, begin, echoed, expose, exposed, queue as queue_send, rebase, settle as settle_send,
    shown, watch,
};

pub(super) const MIGRATION: &str = "
    CREATE TABLE saved_messages (
        chat_id TEXT NOT NULL,
        message_id TEXT NOT NULL,
        at INTEGER NOT NULL,
        PRIMARY KEY (chat_id, message_id),
        FOREIGN KEY (chat_id, message_id) REFERENCES messages (chat_id, id) ON DELETE CASCADE
    ) STRICT, WITHOUT ROWID;
    CREATE INDEX saved_newest ON saved_messages (at, chat_id, message_id);
    CREATE TABLE pins (
        chat_id TEXT NOT NULL,
        message_id TEXT NOT NULL,
        pinned INTEGER NOT NULL CHECK (pinned IN (0, 1)),
        at INTEGER NOT NULL,
        actor BLOB NOT NULL CHECK (length(actor) = 32),
        event TEXT NOT NULL,
        PRIMARY KEY (chat_id, message_id),
        FOREIGN KEY (chat_id, message_id) REFERENCES messages (chat_id, id) ON DELETE CASCADE
    ) STRICT, WITHOUT ROWID;
    CREATE INDEX pins_shelf ON pins (at, chat_id, message_id) WHERE pinned = 1;
    CREATE TABLE pin_sends (
        seq INTEGER PRIMARY KEY REFERENCES outbox (seq) ON DELETE CASCADE,
        chat_id TEXT NOT NULL,
        message_id TEXT NOT NULL,
        pinned INTEGER NOT NULL CHECK (pinned IN (0, 1)),
        at INTEGER NOT NULL,
        event TEXT NOT NULL,
        exposed INTEGER NOT NULL DEFAULT 0
    ) STRICT;
    CREATE INDEX pin_sends_target ON pin_sends (chat_id, message_id, seq);
    CREATE TABLE pin_echoes (
        digest BLOB PRIMARY KEY CHECK (length(digest) = 32),
        chat_id TEXT NOT NULL,
        message_id TEXT NOT NULL,
        pinned INTEGER NOT NULL CHECK (pinned IN (0, 1)),
        at INTEGER NOT NULL,
        event TEXT NOT NULL,
        FOREIGN KEY (chat_id, message_id) REFERENCES messages (chat_id, id) ON DELETE CASCADE
    ) STRICT, WITHOUT ROWID;";

/// The pins this device shows: its own newest action still being sent for
/// a message, otherwise the accepted one. `$me` is this account, the actor
/// of its own actions.
macro_rules! shelf {
    ($me:literal) => {
        concat!(
            "WITH pending AS (",
            sends::pending!(),
            "), shelf AS (
                SELECT chat_id, message_id, pinned, at, ",
            $me,
            " AS actor FROM pending p
                WHERE p.seq = (SELECT max(q.seq) FROM pending q
                    WHERE q.chat_id = p.chat_id AND q.message_id = p.message_id)
                UNION ALL
                SELECT chat_id, message_id, pinned, at, actor FROM pins r
                WHERE NOT EXISTS (SELECT 1 FROM pending q
                    WHERE q.chat_id = r.chat_id AND q.message_id = r.message_id)
            ) "
        )
    };
}

/// Which list a reference belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum List {
    Saved,
    Pinned,
}

/// The accepted state of one message's pin: the newest action by
/// `(at, actor, event)`, a tombstone when `pinned` is false.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pin {
    pub pinned: bool,
    pub at: u64,
    pub actor: [u8; 32],
    pub event: String,
}

/// One listed reference, newest first; `actor` is who pinned it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub chat_id: String,
    pub message_id: String,
    pub at: u64,
    pub actor: Option<[u8; 32]>,
}

/// A keyset position: the last row a page returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct After {
    pub at: u64,
    pub chat_id: String,
    pub message_id: String,
}

/// Save a user message on this device. The caller has checked it is visible.
pub(crate) fn save(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    at: u64,
) -> Result<(), StoreError> {
    conn.prepare_cached(
        "INSERT INTO saved_messages (chat_id, message_id, at)
         SELECT ?1, ?2, ?3 WHERE EXISTS (
             SELECT 1 FROM messages WHERE chat_id = ?1 AND id = ?2 AND system IS NULL
                 AND retracted = 0
         )
         ON CONFLICT DO NOTHING",
    )?
    .execute(params![chat_id, message_id, sql_uint(at)?])?;
    Ok(())
}

pub(crate) fn unsave(conn: &Connection, chat_id: &str, message_id: &str) -> Result<(), StoreError> {
    conn.prepare_cached("DELETE FROM saved_messages WHERE chat_id = ?1 AND message_id = ?2")?
        .execute(params![chat_id, message_id])?;
    Ok(())
}

pub(crate) fn pin(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<Option<Pin>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT pinned, at, actor, event FROM pins WHERE chat_id = ?1 AND message_id = ?2",
        )?
        .query_row(params![chat_id, message_id], |row| {
            Ok(Pin {
                pinned: row.get(0)?,
                at: read_uint(row, 1)?,
                actor: row.get(2)?,
                event: row.get(3)?,
            })
        })
        .optional()?)
}

/// Keep `action` only when it is newer than the accepted one by
/// `(at, actor, event)`, so every device converges whatever order the
/// actions arrive in, and a repeat changes nothing. Returns whether the
/// accepted state changed, its attribution and order included.
pub(crate) fn apply_pin(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    action: &Pin,
) -> Result<bool, StoreError> {
    let stored = conn
        .prepare_cached(
            "INSERT INTO pins (chat_id, message_id, pinned, at, actor, event)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6 WHERE EXISTS (
                 SELECT 1 FROM messages WHERE chat_id = ?1 AND id = ?2 AND system IS NULL
                     AND retracted = 0
             )
             ON CONFLICT(chat_id, message_id) DO UPDATE
             SET pinned = excluded.pinned, at = excluded.at, actor = excluded.actor,
                 event = excluded.event
             WHERE (excluded.at, excluded.actor, excluded.event)
                 > (pins.at, pins.actor, pins.event)",
        )?
        .execute(params![
            chat_id,
            message_id,
            action.pinned,
            sql_uint(action.at)?,
            action.actor,
            action.event
        ])?;
    Ok(stored != 0)
}

/// The messages of one chat this device shows as pinned.
pub(crate) fn pinned_in(
    conn: &Connection,
    chat_id: &str,
    me: &[u8; 32],
) -> Result<HashSet<String>, StoreError> {
    let mut statement = conn.prepare_cached(concat!(
        shelf!("?2"),
        "SELECT message_id FROM shelf WHERE chat_id = ?1 AND pinned = 1"
    ))?;
    let ids = statement.query_map(params![chat_id, me], |row| row.get(0))?;
    Ok(ids.collect::<Result<_, _>>()?)
}

/// A retracted message keeps its row but no reference to it.
pub(crate) fn erase(conn: &Connection, chat_id: &str, message_id: &str) -> Result<(), StoreError> {
    for sql in [
        "DELETE FROM saved_messages WHERE chat_id = ?1 AND message_id = ?2",
        "DELETE FROM pins WHERE chat_id = ?1 AND message_id = ?2",
    ] {
        conn.prepare_cached(sql)?
            .execute(params![chat_id, message_id])?;
    }
    Ok(())
}

/// References newest first after `after`, optionally in one chat, whose
/// message is a user message still visible at `now`; pins as this device
/// shows them to `me`. `keep` decides each row's chat; rows stop once
/// `limit` are kept, and whether one more follows is the second value.
#[allow(
    clippy::too_many_arguments,
    reason = "One keyset query: its scope, position, cutoff, viewer and page size."
)]
pub(crate) fn page(
    conn: &Connection,
    list: List,
    chat_id: Option<&str>,
    after: Option<&After>,
    now: u64,
    me: &[u8; 32],
    limit: usize,
    mut keep: impl FnMut(&str) -> Result<bool, StoreError>,
) -> Result<(Vec<Row>, bool), StoreError> {
    let sql = match list {
        List::Saved => {
            "SELECT r.chat_id, r.message_id, r.at, NULL FROM saved_messages r
             JOIN messages m ON m.chat_id = r.chat_id AND m.id = r.message_id
             WHERE (?1 IS NULL OR r.chat_id = ?1)
               AND (?2 IS NULL OR (r.at, r.chat_id, r.message_id) < (?2, ?3, ?4))
               AND m.system IS NULL AND m.retracted = 0
               AND (m.expires_at IS NULL OR m.expires_at > ?5)
             ORDER BY r.at DESC, r.chat_id DESC, r.message_id DESC"
        }
        List::Pinned => concat!(
            shelf!("?6"),
            "SELECT r.chat_id, r.message_id, r.at, r.actor FROM shelf r
             JOIN messages m ON m.chat_id = r.chat_id AND m.id = r.message_id
             WHERE r.pinned = 1 AND (?1 IS NULL OR r.chat_id = ?1)
               AND (?2 IS NULL OR (r.at, r.chat_id, r.message_id) < (?2, ?3, ?4))
               AND m.system IS NULL AND m.retracted = 0
               AND (m.expires_at IS NULL OR m.expires_at > ?5)
             ORDER BY r.at DESC, r.chat_id DESC, r.message_id DESC"
        ),
    };
    let mut statement = conn.prepare_cached(sql)?;
    let (at, after_chat, after_message) = (
        after.map(|after| sql_uint(after.at)).transpose()?,
        after.map(|after| after.chat_id.as_str()),
        after.map(|after| after.message_id.as_str()),
    );
    let now = sql_uint(now)?;
    let mut rows = match list {
        List::Saved => statement.query(params![chat_id, at, after_chat, after_message, now])?,
        List::Pinned => {
            statement.query(params![chat_id, at, after_chat, after_message, now, me])?
        }
    };
    let mut kept = Vec::new();
    while let Some(row) = rows.next()? {
        let chat_id: String = row.get(0)?;
        if !keep(&chat_id)? {
            continue;
        }
        if kept.len() == limit {
            return Ok((kept, true));
        }
        kept.push(Row {
            chat_id,
            message_id: row.get(1)?,
            at: read_uint(row, 2)?,
            actor: row.get(3)?,
        });
    }
    Ok((kept, false))
}

#[cfg(test)]
mod tests;
