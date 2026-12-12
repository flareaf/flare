//! Encrypted group mentions identify members, not names or delivery leaves
//! (wireframe Q18; docs/guidelines/text.md T1, T3; envelopes.md E4).

use std::collections::HashSet;

use rusqlite::Connection;

use crate::codec::b64url;
use crate::member_id;
use crate::store::{StoreError, members};

const MAX_MENTIONS: usize = 50;

pub(crate) fn resolve(
    conn: &Connection,
    chat_id: &str,
    me: &[u8; 32],
    ids: &[String],
) -> Result<Vec<String>, StoreError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut picks: HashSet<&str> = ids.iter().take(MAX_MENTIONS).map(String::as_str).collect();
    let mut resolved = Vec::with_capacity(picks.len());
    members::visit_active_identities(conn, chat_id, |identity| {
        if identity != me && picks.remove(member_id(identity).as_str()) {
            resolved.push(b64url(identity));
        }
        !picks.is_empty()
    })?;
    Ok(resolved)
}

pub(crate) fn names_me(mentions: &[String], me: &[u8; 32]) -> bool {
    if mentions.is_empty() {
        return false;
    }
    let me = b64url(me);
    mentions.iter().take(MAX_MENTIONS).any(|key| key == &me)
}
