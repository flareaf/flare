//! One device-private draft per chat (docs/guidelines/envelopes.md E1–E3;
//! docs/guidelines/app.md F2, F3; docs/guidelines/text.md T2). A draft is
//! the person's unsent source, the format they chose, the members they
//! picked (id, name and where) and the id of the message it replies to:
//! never a copy of a quote. It lives only in this account's SQLCipher store;
//! no linked history, own-device sync, push or agent view reads this
//! table. Every write, a clear too, takes a new revision from one
//! account-wide clock, so no revision is ever given twice (no ABA), and a
//! write names the revision it replaces and loses to any other.

use rusqlite::{Connection, OptionalExtension, params};

use super::{StoreError, read_optional_uint, read_uint, sql_uint};
use crate::outcome::DraftMention;

// `text_sends` is the dispatch evidence a failed text needs before its
// words may be replaced (outbox/dispatch.rs). Only a person's text entries
// from before it get a record: one with a sealed frame may be at the cell
// and is only ever replayed, never revised; one without a frame is taken
// as never dispatched and is sealed and sent as usual. An older release's
// Retry cleared the frame of a send that may have been taken, and such a
// row cannot be told from one queued offline and never posted; stranding
// every offline message at upgrade would be a certain loss, while that
// narrow window keeps only the risk it already had (delivery.md D17).
// Media, pins, reactions and every other kind keep no record and behave
// as before.
pub(super) const MIGRATION: &str = "
    CREATE TABLE draft_clock (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        last INTEGER NOT NULL
    ) STRICT;
    INSERT INTO draft_clock (id, last) VALUES (1, 0);
    CREATE TABLE chat_drafts (
        chat_id TEXT PRIMARY KEY REFERENCES chats (id) ON DELETE CASCADE,
        revision INTEGER NOT NULL CHECK (revision > 0),
        source TEXT NOT NULL,
        text_format INTEGER,
        mentions TEXT,
        reply_to TEXT,
        live INTEGER NOT NULL CHECK (live IN (0, 1)),
        consumed_revision INTEGER,
        consumed_message TEXT,
        consumed_into INTEGER
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE text_sends (
        seq INTEGER PRIMARY KEY REFERENCES outbox (seq) ON DELETE CASCADE,
        dispatch INTEGER NOT NULL CHECK (dispatch BETWEEN 0 AND 3)
    ) STRICT;
    INSERT INTO text_sends (seq, dispatch)
        SELECT o.seq, CASE WHEN o.body IS NULL THEN 0 ELSE 3 END
        FROM outbox o JOIN messages m ON m.chat_id = o.chat_id AND m.id = o.message_id
        WHERE o.kind = 'message' AND m.mine = 1 AND m.system IS NULL
          AND NOT EXISTS (SELECT 1 FROM attachments a
              WHERE a.chat_id = m.chat_id AND a.message_id = m.id)
          AND NOT EXISTS (SELECT 1 FROM cards c WHERE c.chat_id = m.chat_id AND c.message_id = m.id)
          AND NOT EXISTS (SELECT 1 FROM asks q WHERE q.chat_id = m.chat_id AND q.message_id = m.id);
    ALTER TABLE messages ADD COLUMN text_version INTEGER NOT NULL DEFAULT 0;";

/// What a commit spent: the revision, the message it queued, and the
/// cleared revision it left.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Spent {
    pub revision: u64,
    pub message: String,
    pub cleared: u64,
}

/// A chat's saved draft as `get` reads it.
#[derive(Debug)]
pub(crate) struct Saved {
    pub revision: u64,
    pub source: String,
    pub text_format: Option<u8>,
    pub mentions: Vec<DraftMention>,
    pub reply_to: Option<String>,
    /// Holds words; a cleared or spent draft is a tombstone.
    pub live: bool,
    /// What the last commit spent.
    pub consumed: Option<Spent>,
}

/// What a write keeps. `None` clears the draft.
pub(crate) struct Fields<'a> {
    pub source: &'a str,
    pub text_format: Option<u8>,
    pub mentions: &'a [DraftMention],
    pub reply_to: Option<&'a str>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Write {
    /// Stored under this revision; `flipped` when the chat gained or lost
    /// its draft marker.
    Stored { revision: u64, flipped: bool },
    /// Another write holds this revision; nothing was stored.
    Conflict(u64),
}

pub(crate) fn get(conn: &Connection, chat_id: &str) -> Result<Option<Saved>, StoreError> {
    let row = conn
        .prepare_cached(
            "SELECT revision, source, text_format, mentions, reply_to, live,
                    consumed_revision, consumed_message, consumed_into
             FROM chat_drafts WHERE chat_id = ?1",
        )?
        .query_row([chat_id], |row| {
            let consumed = match (
                read_optional_uint(row, 6)?,
                row.get(7)?,
                read_optional_uint(row, 8)?,
            ) {
                (Some(revision), Some(message), Some(cleared)) => Some(Spent {
                    revision,
                    message,
                    cleared,
                }),
                _ => None,
            };
            Ok((
                read_uint(row, 0)?,
                row.get(1)?,
                row.get(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get(4)?,
                row.get(5)?,
                consumed,
            ))
        })
        .optional()?;
    let Some((revision, source, text_format, mentions, reply_to, live, consumed)) = row else {
        return Ok(None);
    };
    let mentions = match mentions {
        Some(json) => serde_json::from_str(&json).map_err(|_| StoreError::Db)?,
        None => Vec::new(),
    };
    Ok(Some(Saved {
        revision,
        source,
        text_format,
        mentions,
        reply_to,
        live,
        consumed,
    }))
}

/// The chat's current revision and whether it holds words; `(0, false)`
/// before its first write.
fn current(conn: &Connection, chat_id: &str) -> Result<(u64, bool), StoreError> {
    Ok(conn
        .prepare_cached("SELECT revision, live FROM chat_drafts WHERE chat_id = ?1")?
        .query_row([chat_id], |row| Ok((read_uint(row, 0)?, row.get(1)?)))
        .optional()?
        .unwrap_or((0, false)))
}

/// The next revision of this account's one clock.
fn tick(conn: &Connection) -> Result<u64, StoreError> {
    Ok(conn
        .prepare_cached("UPDATE draft_clock SET last = last + 1 WHERE id = 1 RETURNING last")?
        .query_row([], |row| read_uint(row, 0))?)
}

/// Replaces the draft at `expected` (0 before the first) with `fields`, or
/// clears it, in the caller's transaction. A commit's record of what it
/// spent stays.
pub(crate) fn store(
    conn: &Connection,
    chat_id: &str,
    expected: u64,
    fields: Option<&Fields<'_>>,
) -> Result<Write, StoreError> {
    let (revision, was_live) = current(conn, chat_id)?;
    if revision != expected {
        return Ok(Write::Conflict(revision));
    }
    let next = tick(conn)?;
    let mentions = match fields {
        Some(fields) if !fields.mentions.is_empty() => {
            Some(serde_json::to_string(fields.mentions).map_err(|_| StoreError::Db)?)
        }
        _ => None,
    };
    let changed = conn
        .prepare_cached(
            "INSERT INTO chat_drafts (chat_id, revision, source, text_format, mentions, reply_to, live)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (chat_id) DO UPDATE SET
                 revision = excluded.revision, source = excluded.source,
                 text_format = excluded.text_format, mentions = excluded.mentions,
                 reply_to = excluded.reply_to, live = excluded.live
             WHERE chat_drafts.revision = ?8",
        )?
        .execute(params![
            chat_id,
            sql_uint(next)?,
            fields.map_or("", |fields| fields.source),
            fields.and_then(|fields| fields.text_format),
            mentions,
            fields.and_then(|fields| fields.reply_to),
            fields.is_some(),
            sql_uint(expected)?,
        ])?;
    if changed == 0 {
        return Ok(Write::Conflict(current(conn, chat_id)?.0));
    }
    Ok(Write::Stored {
        revision: next,
        flipped: was_live != fields.is_some(),
    })
}

/// Spends the live draft at `revision` on `message_id`, in the transaction
/// that queued it: the draft becomes a tombstone under a new revision that
/// remembers what it was spent on. `None` when that revision is not current.
pub(crate) fn consume(
    conn: &Connection,
    chat_id: &str,
    revision: u64,
    message_id: &str,
) -> Result<Option<u64>, StoreError> {
    let next = tick(conn)?;
    let changed = conn
        .prepare_cached(
            "UPDATE chat_drafts SET revision = ?3, source = '', text_format = NULL,
                 mentions = NULL, reply_to = NULL, live = 0,
                 consumed_revision = ?2, consumed_message = ?4, consumed_into = ?3
             WHERE chat_id = ?1 AND revision = ?2 AND live = 1",
        )?
        .execute(params![
            chat_id,
            sql_uint(revision)?,
            sql_uint(next)?,
            message_id
        ])?;
    Ok((changed == 1).then_some(next))
}

#[cfg(test)]
mod tests;
