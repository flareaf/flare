//! A chat row as the store reads it, the chats a person can open and where
//! their unread rows begin, all at one expiry cutoff (docs/guidelines/app.md
//! F3, F6; envelopes.md E2).

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::{Chat, ChatState, Last};
use crate::outcome::ChatKind;
use crate::store::messages::{self, Stored};
use crate::store::{StoreError, sql_uint};

/// One chat exactly as `list` would show it, its count and last message cut
/// off at the same `now` as the window read with it.
pub(crate) fn listed_by_id(
    conn: &Connection,
    id: &str,
    now: u64,
) -> Result<Option<Chat>, StoreError> {
    Ok(conn
        .prepare_cached(concat!(
            chat_query!("?2"),
            " WHERE c.id = ?1 AND ",
            listed!()
        ))?
        .query_row(params![id, sql_uint(now)?], chat)
        .optional()?)
}

/// The oldest unread row by the summary's own predicate, wherever it is.
pub(crate) fn first_unread(
    conn: &Connection,
    chat_id: &str,
    now: u64,
) -> Result<Option<Stored>, StoreError> {
    let Some(id) = conn
        .prepare_cached(concat!(
            "SELECT u.id FROM chats c JOIN messages u ON u.chat_id = c.id WHERE c.id = ?1 AND ",
            unread!("?2"),
            " ORDER BY u.rowid ASC LIMIT 1"
        ))?
        .query_row(params![chat_id, sql_uint(now)?], |row| {
            row.get::<_, String>(0)
        })
        .optional()?
    else {
        return Ok(None);
    };
    messages::visible(conn, chat_id, &id, now)
}

pub(super) fn chat(row: &Row<'_>) -> rusqlite::Result<Chat> {
    let text: Option<String> = row.get(8)?;
    let last = match text {
        Some(text) => Some(Last {
            text,
            at: row.get::<_, i64>(9)? as u64,
            mine: row.get(10)?,
            retracted: row.get(21)?,
        }),
        None => None,
    };
    let kind: String = row.get(12)?;
    Ok(Chat {
        id: row.get(0)?,
        group_id: row.get(1)?,
        mls_group_id: row.get(2)?,
        peer_identity: row.get(3)?,
        name: row.get(4)?,
        name_from_invite: row.get(5)?,
        unread: row.get(6)?,
        unread_mention: row.get(24)?,
        has_draft: row.get(25)?,
        updated_at: row.get::<_, i64>(7)? as u64,
        last,
        state: match row.get::<_, String>(11)?.as_str() {
            "active" => ChatState::Active,
            "leaving" => ChatState::Leaving,
            "stranded" => ChatState::Stranded,
            "superseded" => ChatState::Superseded,
            _ => ChatState::Removed,
        },
        kind: match kind.as_str() {
            "group" => ChatKind::Group,
            "agent" => ChatKind::Agent,
            _ => ChatKind::Person,
        },
        internal: kind == "own",
        can_post: row.get(13)?,
        people: row.get(14)?,
        agents: row.get(15)?,
        contact_id: row.get(16)?,
        verified: row.get(17)?,
        auto_verified: row.get(18)?,
        key_changed: row.get(19)?,
        key_change_seen: kind == "person" && row.get(20)?,
        timer: row.get(22)?,
        group_photo: row.get(23)?,
    })
}
