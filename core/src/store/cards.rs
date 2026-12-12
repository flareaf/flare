//! Contact cards and issued selectors in SQLCipher (wireframe 9.1, Q15;
//! docs/guidelines/envelopes.md E2–E3; docs/guidelines/keys.md K3).

use rusqlite::{Connection, OptionalExtension, params};

use super::{StoreError, sql_uint};
use crate::cards::CardView;
use crate::outcome::CardKind;

// Issued selectors outlive chat deletion so Reset my code can still revoke them.
pub(crate) const MIGRATION: &str = "
    CREATE TABLE cards_minted (
        selector TEXT PRIMARY KEY,
        chat_id TEXT NOT NULL,
        expires_at INTEGER NOT NULL
    );
    CREATE TABLE cards (
        chat_id TEXT NOT NULL,
        message_id TEXT NOT NULL,
        name TEXT NOT NULL,
        token TEXT,
        PRIMARY KEY (chat_id, message_id),
        FOREIGN KEY (chat_id, message_id) REFERENCES messages (chat_id, id) ON DELETE CASCADE
    );
";

pub(crate) struct Card {
    pub(crate) name: String,
    pub(crate) token: Option<String>,
    pub(crate) issuer: Option<[u8; 32]>,
}

/// `expires_at` is the cell token's Unix time in seconds.
pub(crate) fn minted_insert(
    conn: &Connection,
    selector: &str,
    chat_id: &str,
    expires_at: u64,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO cards_minted (selector, chat_id, expires_at) VALUES (?1, ?2, ?3)",
        params![selector, chat_id, sql_uint(expires_at)?],
    )?;
    Ok(())
}

/// Selectors still worth revoking at `now` (Unix seconds).
pub(crate) fn minted_live(conn: &Connection, now: u64) -> Result<Vec<String>, StoreError> {
    let now = sql_uint(now)?;
    conn.execute("DELETE FROM cards_minted WHERE expires_at <= ?1", [now])?;
    let mut statement =
        conn.prepare_cached("SELECT selector FROM cards_minted WHERE expires_at > ?1")?;
    let rows = statement.query_map([now], |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn minted_remove(conn: &Connection, selector: &str) -> Result<(), StoreError> {
    conn.execute("DELETE FROM cards_minted WHERE selector = ?1", [selector])?;
    Ok(())
}

pub(crate) fn insert(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    name: &str,
    token: Option<&str>,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO cards (chat_id, message_id, name, token) VALUES (?1, ?2, ?3, ?4)",
        params![chat_id, message_id, name, token],
    )?;
    Ok(())
}

macro_rules! visible_card {
    ($columns:literal) => {
        concat!(
            "SELECT ",
            $columns,
            " FROM cards a
              JOIN messages m ON (m.chat_id, m.id) = (a.chat_id, a.message_id)
              JOIN chats c ON c.id = m.chat_id
              WHERE (a.chat_id, a.message_id) = (?1, ?2)
                AND c.kind != 'own' AND c.state != 'superseded' AND c.group_id IS NOT NULL
                AND m.system IS NULL AND NOT m.retracted
                AND (m.expires_at IS NULL OR m.expires_at > ?3)"
        )
    };
}

/// Read the card with its authenticated account identity; `now` is Unix milliseconds.
pub(crate) fn get(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    now: u64,
) -> Result<Option<Card>, StoreError> {
    Ok(conn
        .prepare_cached(visible_card!(
            "a.name, a.token, CASE WHEN NOT m.mine THEN m.sender END"
        ))?
        .query_row(params![chat_id, message_id, sql_uint(now)?], |row| {
            Ok(Card {
                name: row.get(0)?,
                token: row.get(1)?,
                issuer: row.get(2)?,
            })
        })
        .optional()?)
}

/// Project the timeline bubble without reading the token into Rust memory,
/// with this device's choice for its note.
pub(crate) fn view(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    now: u64,
) -> Result<Option<CardView>, StoreError> {
    let card = conn
        .prepare_cached(visible_card!(
            "a.name, NOT m.mine AND m.sender IS NOT NULL AND a.token IS NOT NULL"
        ))?
        .query_row(params![chat_id, message_id, sql_uint(now)?], |row| {
            Ok(CardView {
                name: row.get(0)?,
                can_start: row.get(1)?,
                detail: None,
            })
        })
        .optional()?;
    let Some(mut card) = card else {
        return Ok(None);
    };
    card.detail = super::card_display::detail(conn, chat_id, message_id, CardKind::Contact)?;
    Ok(Some(card))
}

#[cfg(test)]
mod tests;
