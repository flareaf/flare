//! A held file and the copy its agent sent the sponsor to open: linked only
//! within one private room, by the hold's own id, when both describe the
//! same one file (ARCHITECTURE.md §6; docs/guidelines/envelopes.md E2, E4).

use rusqlite::{Connection, OptionalExtension, params};

use crate::outcome::{FileLine, HeldContent};
use crate::store::StoreError;

/// A review copy may arrive before its hold, so it waits in `held_reviews`
/// until the hold names it or settles.
pub(in crate::store) const REVIEW_MIGRATION: &str =
    "ALTER TABLE held_sends ADD COLUMN review_message TEXT;
CREATE TABLE held_reviews (
    private_chat TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    host_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    file TEXT NOT NULL,
    PRIMARY KEY (private_chat, host_id)
) STRICT;";

/// The one file of message `message_id` as stored in `private_chat`, when
/// `sender` sent it under `blob_id`: its name, type and size.
pub(crate) fn stored_copy(
    conn: &Connection,
    private_chat: &str,
    message_id: &str,
    sender: &[u8; 32],
    blob_id: &str,
) -> Result<Option<(Option<String>, String, u64)>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT a.name, a.media_type, a.size FROM messages m
             JOIN attachments a ON (a.chat_id, a.message_id) = (m.chat_id, m.id)
             WHERE m.chat_id = ?1 AND m.id = ?2 AND m.sender = ?3 AND m.mine = 0
               AND m.system IS NULL AND a.blob_id = ?4
               AND (SELECT count(*) FROM attachments b
                    WHERE (b.chat_id, b.message_id) = (m.chat_id, m.id)) = 1",
        )?
        .query_row(params![private_chat, message_id, sender, blob_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)? as u64))
        })
        .optional()?)
}

/// Called only for the room's own agent's media in its private room, once
/// the message is stored. True when an open hold now opens its copy.
pub(crate) fn review_arrived(
    conn: &Connection,
    private_chat: &str,
    host_id: &str,
    message_id: &str,
    file: &FileLine,
) -> Result<bool, StoreError> {
    let file = serde_json::to_string(file).map_err(|_| StoreError::Db)?;
    conn.prepare_cached(
        "INSERT INTO held_reviews (private_chat, host_id, message_id, file)
         VALUES (?1, ?2, ?3, ?4) ON CONFLICT (private_chat, host_id) DO NOTHING",
    )?
    .execute(params![private_chat, host_id, message_id, file])?;
    link(conn, private_chat, host_id)
}

/// Link an open hold to the review copy waiting under its id when both
/// describe the same one file: name, type and size.
pub(super) fn link(
    conn: &Connection,
    private_chat: &str,
    host_id: &str,
) -> Result<bool, StoreError> {
    let found = conn
        .prepare_cached(
            "SELECT h.preview, r.message_id, r.file FROM held_sends h
             JOIN held_reviews r ON r.private_chat = h.private_chat AND r.host_id = h.host_id
             WHERE h.private_chat = ?1 AND h.host_id = ?2 AND h.send IS NULL
               AND h.review_message IS NULL",
        )?
        .query_row(params![private_chat, host_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .optional()?;
    let Some((preview, message, file)) = found else {
        return Ok(false);
    };
    let content: HeldContent = serde_json::from_str(&preview).map_err(|_| StoreError::Db)?;
    let file: FileLine = serde_json::from_str(&file).map_err(|_| StoreError::Db)?;
    if !matches!(&content, HeldContent::Media { files, .. } if files.as_slice() == [file]) {
        return Ok(false);
    }
    Ok(conn
        .prepare_cached(
            "UPDATE held_sends SET review_message = ?3
             WHERE private_chat = ?1 AND host_id = ?2 AND send IS NULL",
        )?
        .execute(params![private_chat, host_id, message])?
        != 0)
}

/// A settled hold keeps no copy to open.
pub(super) fn forget(
    conn: &Connection,
    private_chat: &str,
    host_id: &str,
) -> Result<(), StoreError> {
    conn.prepare_cached("DELETE FROM held_reviews WHERE private_chat = ?1 AND host_id = ?2")?
        .execute(params![private_chat, host_id])?;
    Ok(())
}
