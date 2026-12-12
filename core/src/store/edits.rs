//! Edit and retract sent texts in the encrypted timeline (ARCHITECTURE.md §1,
//! D10; docs/guidelines/envelopes.md E2).

use rusqlite::{Connection, params};

use super::{StoreError, card_display, history::incoming, messages, outbox, references, sql_uint};

pub(super) const MIGRATION: &str = "
    ALTER TABLE messages ADD COLUMN edited_at INTEGER;
    ALTER TABLE messages ADD COLUMN edit_event TEXT;
    ALTER TABLE messages ADD COLUMN retracted INTEGER NOT NULL DEFAULT 0;";

// Keep target lookup and both writes on the same eligibility rule. Captions
// and ask questions have text in the timeline, but their sidecars own it.
macro_rules! text_row {
    ($statement:literal, $suffix:literal) => {
        concat!(
            $statement,
            " WHERE chat_id = ?1 AND id = ?2 AND system IS NULL
              AND state IN ('sent', 'received') AND (text <> '' OR retracted = 1)
              AND NOT EXISTS (SELECT 1 FROM asks a
                  WHERE a.chat_id = messages.chat_id AND a.message_id = messages.id)
              AND NOT EXISTS (SELECT 1 FROM attachments f
                  WHERE f.chat_id = messages.chat_id AND f.message_id = messages.id)
              AND NOT EXISTS (SELECT 1 FROM cards c
                  WHERE c.chat_id = messages.chat_id AND c.message_id = messages.id)",
            $suffix
        )
    };
}

/// Return an eligible durable text or its tombstone. The caller checks authorship
/// and the mutation window.
pub fn text_target(
    conn: &Connection,
    chat_id: &str,
    id: &str,
) -> Result<Option<messages::Stored>, StoreError> {
    if !conn
        .prepare_cached(text_row!("SELECT 1 FROM messages", ""))?
        .exists(params![chat_id, id])?
    {
        return Ok(None);
    }
    messages::get(conn, chat_id, id)
}

/// The envelope id breaks ties between edits stamped in the same millisecond.
/// The winning edit replaces the format marker with its own, absent too: a
/// later edit never inherits, and a late loser never restores, a format.
/// An authenticated live edit binds its marker to its revision.
pub fn apply(
    conn: &Connection,
    chat_id: &str,
    id: &str,
    text: &str,
    text_format: Option<u8>,
    at: u64,
    event: &str,
) -> Result<bool, StoreError> {
    write(conn, chat_id, id, text, text_format, at, event, true)
}

/// [`apply`] for an edit read from a portable copy (linked history):
/// plain source with no marker, bound to nothing, so the live copy of that
/// exact edit, when it arrives, replaces it with its own source and marker.
/// An older edit never does.
pub fn apply_portable(
    conn: &Connection,
    chat_id: &str,
    id: &str,
    text: &str,
    at: u64,
    event: &str,
) -> Result<bool, StoreError> {
    write(conn, chat_id, id, text, None, at, event, false)
}

#[allow(clippy::too_many_arguments)]
fn write(
    conn: &Connection,
    chat_id: &str,
    id: &str,
    text: &str,
    text_format: Option<u8>,
    at: u64,
    event: &str,
    live: bool,
) -> Result<bool, StoreError> {
    // The same edit is matched by its id before any time is compared: an
    // MLS receipt clamps the sender's clock and a portable copy keeps the
    // exporter's, so their stamps may differ. Only the live copy replaces
    // an unbound (portable) copy of it, bringing its source and marker but
    // keeping the stored edit time, so the edit's time never moves; different
    // edits keep their order. Every edit that wins takes the message's
    // sender-approved preview with it (envelopes.md E11), words kept or not,
    // and every choice this device made for the old card.
    let changed =
        conn.prepare_cached(text_row!(
            "UPDATE messages SET text = ?3,
                 edited_at = CASE WHEN edit_event = ?5 THEN edited_at ELSE ?4 END,
                 edit_event = ?5, text_format = ?6, format_event = CASE WHEN ?7 THEN ?5 END,
                 link_preview = NULL",
            " AND retracted = 0 AND CASE WHEN edit_event = ?5
                 THEN ?7 AND format_event IS NOT edit_event
                 ELSE edited_at IS NULL OR (edited_at, edit_event) < (?4, ?5) END"
        ))?
        .execute(params![
            chat_id,
            id,
            text,
            sql_uint(at)?,
            event,
            text_format,
            live
        ])? != 0;
    if changed {
        card_display::clear(conn, chat_id, id)?;
    }
    Ok(changed)
}

/// Keep the timeline row but erase its words, format, edit stamp and
/// reactions. The caller saves this alongside its MLS state or outbox work
/// in one transaction.
pub fn retract(conn: &Connection, chat_id: &str, id: &str) -> Result<bool, StoreError> {
    let key = params![chat_id, id];
    let changed = conn
        .prepare_cached(text_row!(
            "UPDATE messages SET text = '', text_format = NULL, format_event = NULL,
                 edited_at = NULL, edit_event = NULL, retracted = 1, link_preview = NULL",
            " AND retracted = 0"
        ))?
        .execute(key)?;
    if changed == 0 {
        return Ok(false);
    }
    conn.prepare_cached("DELETE FROM reactions WHERE chat_id = ?1 AND message_id = ?2")?
        .execute(key)?;
    card_display::clear(conn, chat_id, id)?;
    references::erase(conn, chat_id, id)?;
    outbox::cancel_targeted_actions(conn, chat_id, id, false)?;
    let group_id: Option<String> = conn.query_row(
        "SELECT group_id FROM chats WHERE id = ?1",
        [chat_id],
        |row| row.get(0),
    )?;
    if let Some(group_id) = group_id {
        incoming::prune_retracted(conn, &group_id, id)?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
