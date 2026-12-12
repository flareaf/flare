//! Chats and their messages as the device keeps them: the only place a
//! name or a text exists in the clear, inside the encrypted store
//! (ARCHITECTURE.md §1, §7; docs/guidelines/envelopes.md E2;
//! docs/guidelines/app.md F3).

use rusqlite::{Connection, OptionalExtension, params};

use super::{StoreError, contacts};
use crate::outcome::ChatKind;

#[derive(Clone, Debug)]
pub struct Chat {
    pub id: String,
    pub state: ChatState,
    pub kind: ChatKind,
    pub(crate) internal: bool,
    pub can_post: bool,
    pub people: u32,
    pub agents: u32,
    pub contact_id: Option<String>,
    pub verified: bool,
    pub auto_verified: bool,
    pub key_changed: bool,
    pub key_change_seen: bool,
    pub group_id: Option<String>,
    pub mls_group_id: Vec<u8>,
    pub peer_identity: Option<Vec<u8>>,
    pub name: Option<String>,
    pub group_photo: Option<String>,
    pub name_from_invite: Option<String>,
    pub unread: u32,
    /// An unread visible user message names this account as a mention.
    pub unread_mention: bool,
    /// This device keeps a draft with words for the chat (drafts.rs).
    pub(crate) has_draft: bool,
    pub updated_at: u64,
    pub last: Option<Last>,
    pub timer: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct Last {
    pub text: String,
    pub at: u64,
    pub mine: bool,
    pub retracted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatState {
    Active,
    Leaving,
    Removed,
    /// Our MLS membership is live, but the direct chat has no peer leaf.
    Stranded,
    Superseded,
}

impl ChatState {
    fn text(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Leaving => "leaving",
            Self::Removed => "removed",
            Self::Stranded => "stranded",
            Self::Superseded => "superseded",
        }
    }
}

/// Received user messages and missed calls after the read marker that are
/// not yet due at `$now`: the summary's count and a window's first unread.
macro_rules! unread {
    ($now:literal) => {
        concat!(
            "u.chat_id = c.id AND u.mine = 0 AND u.rowid > c.read_rowid
              AND (u.system IS NULL OR json_extract(u.system, '$.kind') = 'call_missed')
              AND (u.expires_at IS NULL OR u.expires_at > ",
            $now,
            ")"
        )
    };
}

/// A conversation a person may open: never internal or superseded; an agent room with its agent.
macro_rules! listed {
    () => {
        "c.group_id IS NOT NULL AND c.state != 'superseded' AND c.kind != 'own'
           AND (c.kind != 'agent' OR EXISTS (SELECT 1 FROM members WHERE chat_id = c.id AND kind = 'agent'))"
    };
}

/// A chat with its last message at the cutoff `$now`; `unread` counts the
/// received messages stored after its read marker, in the query. Neither
/// counts nor shows a message due by then, whether or not it was swept.
/// An engagement room's opener counts as its first message (agents.md A8):
/// the preview shows what the link offered until anyone writes.
/// Whether one of those unread rows mentions me is an existence probe on
/// the mention index, never a count or a text match; whether a draft is
/// kept is one probe of the drafts key and changes neither order nor count.
macro_rules! chat_query {
    ($now:literal) => {
        concat!(
            "SELECT c.id, c.group_id, c.mls_group_id, c.peer_identity, coalesce(c.name, p.name),
        c.name_from_invite,
        (SELECT count(*) FROM messages u WHERE ",
            unread!($now),
            "),
        c.updated_at, coalesce(json_extract(m.system, '$.text.opener'), m.text), m.at, m.mine,
        c.state, c.kind, c.can_post,
        (SELECT count(*) FROM members WHERE chat_id = c.id AND kind = 'person' AND left_at IS NULL),
        (SELECT count(*) FROM members WHERE chat_id = c.id AND kind = 'agent' AND left_at IS NULL),
        p.id, coalesce(p.identity = p.verified_key, 0), p.auto_verified_at IS NOT NULL,
        p.changed_key IS NOT NULL, coalesce(p.changed_seen, 0), m.retracted, c.timer,
        c.group_photo,
        EXISTS (SELECT 1 FROM messages u INDEXED BY messages_mentioning_me WHERE ",
            unread!($now),
            " AND u.mentions_me = 1 AND u.system IS NULL AND u.retracted = 0),
        EXISTS (SELECT 1 FROM chat_drafts d WHERE d.chat_id = c.id AND d.live = 1)
    FROM chats c
    LEFT JOIN contacts p ON p.identity = c.peer_identity AND p.removed = 0
    LEFT JOIN messages m ON m.rowid = (
        SELECT max(rowid) FROM messages WHERE chat_id = c.id
          AND (system IS NULL OR json_extract(system, '$.kind') = 'engagement_opener')
          AND (expires_at IS NULL OR expires_at > ",
            $now,
            "))"
        )
    };
}

/// Rows that mention me are few, so an unread one is found without counting.
pub(crate) const MENTION_MIGRATION: &str =
    "CREATE INDEX messages_mentioning_me ON messages (chat_id) WHERE mentions_me = 1;";

mod listed;
use listed::chat;
pub(crate) use listed::{first_unread, listed_by_id};

/// Ordinary lookups cut off at the database's own clock.
const CHAT: &str = chat_query!("CAST(unixepoch('subsec') * 1000 AS INTEGER)");

pub struct NewChat<'a> {
    pub id: &'a str,
    pub mls_group_id: &'a [u8],
    pub group_id: Option<&'a str>,
    pub peer_identity: Option<&'a [u8]>,
    pub name_from_invite: Option<&'a str>,
    pub kind: ChatKind,
}

pub fn insert(conn: &Connection, new: &NewChat<'_>, now: u64) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO chats (id, group_id, mls_group_id, peer_identity, name_from_invite,
             created_at, updated_at, kind)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7)",
        params![
            new.id,
            new.group_id,
            new.mls_group_id,
            new.peer_identity,
            new.name_from_invite,
            now as i64,
            match new.kind {
                ChatKind::Person => "person",
                ChatKind::Group => "group",
                ChatKind::Agent => "agent",
            },
        ],
    )?;
    Ok(())
}

/// The chats, by their newest message's arrival, newest first; a chat with
/// no message yet (just started) comes before them.
pub fn list(conn: &Connection) -> Result<Vec<Chat>, StoreError> {
    let mut statement = conn.prepare(&format!(
        "{CHAT} WHERE {}
         ORDER BY m.rowid IS NOT NULL, m.rowid DESC, c.updated_at DESC, c.id",
        listed!()
    ))?;
    let rows = statement.query_map([], chat)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn by_id(conn: &Connection, id: &str) -> Result<Option<Chat>, StoreError> {
    let row = conn
        .query_row(
            &format!("{CHAT} WHERE c.id = ?1 AND c.kind != 'own'"),
            params![id],
            chat,
        )
        .optional()?;
    Ok(row)
}

/// Active rooms and direct chats, even where only admins may post text.
/// The own group has its own admission-aware application queue.
pub(crate) fn active_conversations(conn: &Connection) -> Result<Vec<String>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT id FROM chats
         WHERE group_id IS NOT NULL AND state = 'active' AND kind != 'own'",
    )?;
    let ids = statement.query_map([], |row| row.get(0))?;
    Ok(ids.collect::<Result<_, _>>()?)
}

/// Internal worker lookup: includes the private account group.
pub(crate) fn target_by_id(conn: &Connection, id: &str) -> Result<Option<Chat>, StoreError> {
    Ok(conn
        .query_row(&format!("{CHAT} WHERE c.id = ?1"), params![id], chat)
        .optional()?)
}

pub fn by_group(conn: &Connection, group_id: &str) -> Result<Option<Chat>, StoreError> {
    let row = conn
        .query_row(
            &format!("{CHAT} WHERE c.group_id = ?1 AND c.kind != 'own'"),
            params![group_id],
            chat,
        )
        .optional()?;
    Ok(row)
}

/// An MLS group cannot be installed under a different delivery namespace.
pub(crate) fn mls_bound_elsewhere(
    conn: &Connection,
    mls_group_id: &[u8],
    group_id: &str,
) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM chats WHERE mls_group_id = ?1 AND group_id IS NOT ?2)
             OR EXISTS(SELECT 1 FROM own_group WHERE mls_group_id = ?1 AND group_id IS NOT ?2)",
        params![mls_group_id, group_id],
        |row| row.get(0),
    )?)
}

pub fn by_peer(conn: &Connection, identity: &[u8]) -> Result<Option<Chat>, StoreError> {
    let row = conn
        .query_row(
            &format!(
                "{CHAT} WHERE c.peer_identity = ?1 AND c.group_id IS NOT NULL
                 AND c.state = 'active' AND c.kind = 'person'
                 AND NOT EXISTS (SELECT 1 FROM contacts WHERE identity = ?1 AND removed)"
            ),
            params![identity],
            chat,
        )
        .optional()?;
    Ok(row)
}

pub(crate) fn agent_chat(conn: &Connection, key: &[u8; 32]) -> Result<Option<Chat>, StoreError> {
    Ok(conn
        .query_row(
            &format!(
                "{CHAT} WHERE c.peer_identity = ?1 AND c.group_id IS NOT NULL
          AND c.state = 'active' AND c.kind = 'agent' AND c.can_post
          ORDER BY c.updated_at DESC, c.id LIMIT 1"
            ),
            [key.as_slice()],
            chat,
        )
        .optional()?)
}

/// Retire dead directs, including a locally removed contact's stale route,
/// only once a replacement has a delivery group.
pub fn supersede(
    conn: &Connection,
    identity: &[u8; 32],
    new_chat_id: &str,
) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE chats SET state = 'superseded'
         WHERE peer_identity = ?1 AND id != ?2 AND kind = 'person'
           AND (state IN ('removed', 'stranded') OR (state = 'active'
               AND EXISTS (SELECT 1 FROM contacts WHERE identity = ?1 AND removed)))",
        params![identity.as_slice(), new_chat_id],
    )?;
    contacts::set_chat(conn, identity, new_chat_id)
}

pub fn set_group(conn: &Connection, id: &str, group_id: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE chats SET group_id = ?2 WHERE id = ?1",
        params![id, group_id],
    )?;
    Ok(())
}

pub fn set_name(conn: &Connection, id: &str, name: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE chats SET name = ?2 WHERE id = ?1",
        params![id, name],
    )?;
    Ok(())
}

pub fn set_can_post(conn: &Connection, id: &str, can_post: bool) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE chats SET can_post = ?2 WHERE id = ?1",
        params![id, can_post],
    )?;
    Ok(())
}

pub fn set_leaving(conn: &Connection, id: &str, at: u64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE chats SET state = 'leaving', leave_sent_at = ?2 WHERE id = ?1",
        params![id, at as i64],
    )?;
    Ok(())
}

pub fn delete(conn: &Connection, id: &str) -> Result<(), StoreError> {
    conn.execute("DELETE FROM outbox WHERE chat_id = ?1", params![id])?;
    conn.execute("DELETE FROM messages WHERE chat_id = ?1", params![id])?;
    conn.execute("DELETE FROM members WHERE chat_id = ?1", params![id])?;
    conn.execute("DELETE FROM chats WHERE id = ?1", params![id])?;
    Ok(())
}

/// Whether a send or locally requested leave has yet to reach the cell.
pub fn sending(conn: &Connection, chat_id: &str) -> Result<bool, StoreError> {
    let held = conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM chats WHERE id = ?1 AND kind != 'own' AND (
                 (state = 'leaving' AND leave_sent_at = 0)
                 OR EXISTS (SELECT 1 FROM outbox WHERE chat_id = ?1 AND failed = 0)
             )
         )",
        params![chat_id],
        |row| row.get(0),
    )?;
    Ok(held)
}

pub fn set_state(conn: &Connection, id: &str, state: ChatState) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE chats SET state = ?2 WHERE id = ?1",
        params![id, state.text()],
    )?;
    Ok(())
}

pub fn rejoined(conn: &Connection, id: &str, mls_group_id: &[u8]) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE chats SET mls_group_id = ?2, state = 'active', leave_sent_at = NULL WHERE id = ?1",
        params![id, mls_group_id],
    )?;
    Ok(())
}

pub(crate) fn has_sponsor_room(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM chats WHERE kind = 'agent' AND group_id IS NOT NULL)",
        [],
        |row| row.get(0),
    )?)
}

pub fn active_group_chats(conn: &Connection) -> Result<Vec<String>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT id FROM chats WHERE group_id IS NOT NULL AND state IN ('active', 'stranded')
         AND kind != 'own' ORDER BY id",
    )?;
    let rows = statement.query_map([], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
#[path = "chats_tests.rs"]
mod tests;
