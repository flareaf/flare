//! This device's display choices for typed cards, in this account's
//! SQLCipher store and nowhere else (docs/guidelines/envelopes.md E2;
//! docs/guidelines/app.md F3; docs/guidelines/release.md R9). A minimized
//! card is one row naming its message, its kind and the revision it was
//! chosen at: never a link, words, an image or a member. The web previews
//! switch is one local boolean, on until the person turns it off. Neither is
//! a signed setting, and no own-group sync or transferred history
//! carries them; a message's removal takes its rows with it, and a winning
//! edit or a retraction clears them (`clear`).

use rusqlite::{Connection, OptionalExtension, params};

use super::{StoreError, read_uint, sql_uint};
use crate::outcome::{CardDetail, CardKind};

pub(super) const MIGRATION: &str = "
    CREATE TABLE card_display (
        chat_id TEXT NOT NULL,
        message_id TEXT NOT NULL,
        kind TEXT NOT NULL CHECK (kind IN ('contact', 'ask', 'web')),
        revision INTEGER NOT NULL CHECK (revision >= 0),
        PRIMARY KEY (chat_id, message_id, kind),
        FOREIGN KEY (chat_id, message_id) REFERENCES messages (chat_id, id) ON DELETE CASCADE
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE web_preview_display (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        shown INTEGER NOT NULL CHECK (shown IN (0, 1))
    ) STRICT;";

fn name(kind: CardKind) -> &'static str {
    match kind {
        CardKind::Contact => "contact",
        CardKind::Ask => "ask",
        CardKind::Web => "web",
    }
}

/// The revision a choice is bound to: the message's winning edit stamp, or
/// zero while it was never edited.
pub(crate) fn revision(edited_at: Option<u64>) -> u64 {
    edited_at.unwrap_or(0)
}

/// This device's choice for a card the caller found may be minimized now,
/// at the message's current revision; `None` without that message.
pub(crate) fn detail(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    kind: CardKind,
) -> Result<Option<CardDetail>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT coalesce(m.edited_at, 0), EXISTS (
                 SELECT 1 FROM card_display d
                 WHERE (d.chat_id, d.message_id, d.kind) = (m.chat_id, m.id, ?3)
                   AND d.revision = coalesce(m.edited_at, 0))
             FROM messages m WHERE m.chat_id = ?1 AND m.id = ?2",
        )?
        .query_row(params![chat_id, message_id, name(kind)], |row| {
            Ok(CardDetail {
                revision: read_uint(row, 0)?,
                compact: row.get(1)?,
            })
        })
        .optional()?)
}

/// The state asked for, whatever was there: minimized at `revision`, or
/// no row at all.
pub(crate) fn set(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    kind: CardKind,
    revision: u64,
    compact: bool,
) -> Result<(), StoreError> {
    if compact {
        conn.prepare_cached(
            "INSERT INTO card_display (chat_id, message_id, kind, revision) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (chat_id, message_id, kind) DO UPDATE SET revision = excluded.revision",
        )?
        .execute(params![
            chat_id,
            message_id,
            name(kind),
            sql_uint(revision)?
        ])?;
    } else {
        conn.prepare_cached(
            "DELETE FROM card_display WHERE chat_id = ?1 AND message_id = ?2 AND kind = ?3",
        )?
        .execute(params![chat_id, message_id, name(kind)])?;
    }
    Ok(())
}

/// Every choice for one message, in the caller's transaction: its words
/// changed or it was retracted, so nothing chosen for the old card stays.
pub(crate) fn clear(conn: &Connection, chat_id: &str, message_id: &str) -> Result<(), StoreError> {
    conn.prepare_cached("DELETE FROM card_display WHERE chat_id = ?1 AND message_id = ?2")?
        .execute([chat_id, message_id])?;
    Ok(())
}

/// Whether this device draws web previews: on until turned off.
#[cfg(feature = "private-link-previews")]
pub(crate) fn web_shown(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached("SELECT shown FROM web_preview_display WHERE id = 1")?
        .query_row([], |row| row.get(0))
        .optional()?
        .unwrap_or(true))
}

#[cfg(feature = "private-link-previews")]
pub(crate) fn set_web_shown(conn: &Connection, shown: bool) -> Result<(), StoreError> {
    conn.prepare_cached(
        "INSERT INTO web_preview_display (id, shown) VALUES (1, ?1)
         ON CONFLICT (id) DO UPDATE SET shown = excluded.shown",
    )?
    .execute([shown])?;
    Ok(())
}

#[cfg(test)]
mod tests;
