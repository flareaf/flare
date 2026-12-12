//! A peer name's original edit wins over admission snapshots (D5, §7;
//! envelopes.md E1 and text.md T1). These stamps stay inside MLS.

use rusqlite::{Connection, params};

use super::StoreError;
use crate::codec::unb64url;
use crate::text::clean_name;

pub(crate) const MIGRATION: &str = "
    ALTER TABLE account ADD COLUMN name_at INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE account ADD COLUMN name_event TEXT NOT NULL DEFAULT '';
    ALTER TABLE chats ADD COLUMN name_at INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE chats ADD COLUMN name_event TEXT NOT NULL DEFAULT '';
    ALTER TABLE members ADD COLUMN name_at INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE members ADD COLUMN name_event TEXT NOT NULL DEFAULT '';";

#[derive(Clone, Copy, Default)]
pub(crate) struct Stamp<'a> {
    at: i64,
    event: &'a str,
}

impl<'a> Stamp<'a> {
    pub(crate) fn checked(versioned: bool, at: u64, event: &'a str) -> Option<Self> {
        if !versioned {
            return Some(Self::default());
        }
        let at = i64::try_from(at).ok()?;
        (at > 0 && unb64url(event).is_some_and(|id| id.len() == 16)).then_some(Self { at, event })
    }
}

pub(crate) fn direct(
    conn: &Connection,
    chat: &str,
    peer: &[u8; 32],
    name: &str,
    stamp: Stamp<'_>,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "UPDATE chats SET name = ?3, name_at = ?4, name_event = ?5
         WHERE id = ?1 AND peer_identity = ?2 AND kind = 'person'
           AND ((name_at, name_event) < (?4, ?5)
             OR (?4 = 0 AND name_at = 0 AND name IS NOT ?3))",
        )?
        .execute(params![chat, peer, name, stamp.at, stamp.event])?
        != 0)
}

pub(crate) fn member(
    conn: &Connection,
    chat: &str,
    peer: &[u8; 32],
    raw: &str,
    stamp: Stamp<'_>,
) -> Result<bool, StoreError> {
    let Some(name) = clean_name(raw) else {
        return Ok(false);
    };
    Ok(conn
        .prepare_cached(
            "UPDATE members SET name = ?3, name_at = ?4, name_event = ?5
         WHERE chat_id = ?1 AND identity = ?2 AND left_at IS NULL
           AND ((name_at, name_event) < (?4, ?5)
             OR (?4 = 0 AND name_at = 0 AND name IS NOT ?3))",
        )?
        .execute(params![chat, peer, name, stamp.at, stamp.event])?
        != 0)
}
