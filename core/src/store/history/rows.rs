//! Portable timeline rows for linked-device history (ARCHITECTURE.md D12;
//! docs/guidelines/envelopes.md E1, E2, E6; docs/guidelines/text.md T2, T5).

use std::collections::HashSet;
use std::io::{self, Write};

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::blob::padme::sealed_len;
use crate::clock::unix_millis;
use crate::codec::{b64url, unb64url};
use crate::history::archive::{
    Archive, ArchivedChat, ArchivedMessage, MAX_SEALED_BYTES, VERSION, valid_group_id,
    valid_message_id,
};
use crate::store::{StoreError, edits, read_optional_uint, sql_uint};
use crate::text::clean_portable_text;

use super::incoming;

/// Project one timeline per delivery id, including validated archives that
/// still await an ordinary Welcome. This never creates local chats.
/// `None` means the projection alone would exceed the sealed archive limit.
pub(crate) fn export_chats(conn: &Connection) -> Result<Option<Vec<ArchivedChat>>, StoreError> {
    export_bounded(conn, MAX_SEALED_BYTES, unix_millis())
}

fn export_bounded(
    conn: &Connection,
    limit: u64,
    now: u64,
) -> Result<Option<Vec<ArchivedChat>>, StoreError> {
    let now_sql = sql_uint(now)?;
    let mut groups = conn.prepare_cached(
        "SELECT c.group_id, c.id, c.state IN ('active', 'stranded', 'leaving')
             AND EXISTS (SELECT 1 FROM history_chats h WHERE h.group_id = c.group_id)
         FROM chats c
         WHERE c.kind IN ('person', 'group') AND c.state != 'superseded' AND c.group_id IS NOT NULL
         UNION ALL
         SELECT h.group_id, NULL, 1 FROM history_chats h
         WHERE NOT EXISTS (SELECT 1 FROM chats c WHERE c.group_id = h.group_id)
           AND h.group_id IS NOT (SELECT group_id FROM own_group WHERE singleton = 1)",
    )?;
    let mut messages = conn.prepare_cached(
        "SELECT id, mine, text, at, sender, reply_to, forwarded, edited_at, edit_event, retracted,
                expires_at, mentions_me
         FROM messages
         WHERE chat_id = ?1 AND system IS NULL AND state IN ('sent', 'received')
           AND (expires_at IS NULL OR expires_at > ?2)
           AND NOT EXISTS (SELECT 1 FROM forgotten f WHERE f.id = messages.id)
         ORDER BY rowid",
    )?;
    let mut existing =
        conn.prepare_cached("SELECT 1 FROM messages WHERE chat_id = ?1 AND id = ?2")?;
    let mut budget = Budget { bytes: 0, limit };
    if !budget.add(&Archive {
        v: VERSION,
        chats: Vec::new(),
        contacts: Vec::new(),
        blocks: Vec::new(),
        settings: Default::default(),
    })? {
        return Ok(None);
    }
    let mut out = Vec::new();
    let mut groups = groups.query([])?;
    while let Some(group) = groups.next()? {
        let group_id: String = group.get(0)?;
        if !valid_group_id(&group_id) {
            continue;
        }
        let local: Option<String> = group.get(1)?;
        let mut chat = ArchivedChat {
            group_id,
            messages: Vec::new(),
        };
        let another_chat = !out.is_empty();
        if group.get(2)? {
            let mut seen = HashSet::new();
            for message in staged_messages(conn, &chat.group_id)? {
                // Validated packet ids are 16 bytes in unpadded base64url.
                let id = <[u8; 22]>::try_from(message.id.as_bytes()).map_err(|_| StoreError::Db)?;
                if !seen.insert(id) || message.is_expired(now) {
                    continue;
                }
                if let Some(local) = &local
                    && existing.exists(params![local, message.id])?
                {
                    continue;
                }
                if !budget.push(&mut chat, message, another_chat)? {
                    return Ok(None);
                }
            }
        }
        if let Some(local) = local {
            let mut rows = messages.query(params![local, now_sql])?;
            while let Some(row) = rows.next()? {
                let id: &str = row.get_ref(0)?.as_str().map_err(|_| StoreError::Db)?;
                if !valid_message_id(id) {
                    continue;
                }
                let retracted: bool = row.get(9)?;
                let text = if retracted {
                    String::new()
                } else {
                    // Archive v1 holds readable source cleaned as older
                    // readers check it: no format, joiners or indentation.
                    let text =
                        clean_portable_text(row.get_ref(2)?.as_str().map_err(|_| StoreError::Db)?);
                    if text.is_empty() {
                        continue;
                    }
                    text
                };
                let sender: Option<[u8; 32]> = row.get(4)?;
                let reply_to: Option<String> = row.get(5)?;
                let message = ArchivedMessage {
                    id: id.into(),
                    mine: row.get(1)?,
                    text,
                    at: row.get::<_, i64>(3)? as u64,
                    expires_at: read_optional_uint(row, 10)?,
                    sender: sender.map(|key| b64url(&key)),
                    reply_to: reply_to.filter(|id| valid_message_id(id)),
                    forwarded: row.get(6)?,
                    mentions_me: row.get(11)?,
                    edited_at: read_optional_uint(row, 7)?,
                    edit_event: row.get(8)?,
                    retracted,
                };
                if !budget.push(&mut chat, message, another_chat)? {
                    return Ok(None);
                }
            }
        }
        if !chat.messages.is_empty() {
            out.push(chat);
        }
    }
    out.sort_unstable_by(|a, b| a.group_id.cmp(&b.group_id));
    Ok(Some(out))
}

fn staged_messages(conn: &Connection, group_id: &str) -> Result<Vec<ArchivedMessage>, StoreError> {
    let mut packets =
        conn.prepare_cached("SELECT packet FROM history_chats WHERE group_id = ?1")?;
    let mut rows = packets.query([group_id])?;
    let row = rows.next()?.ok_or(StoreError::Db)?;
    let packet = row.get_ref(0)?.as_blob().map_err(|_| StoreError::Db)?;
    if !(1..=MAX_SEALED_BYTES).contains(&sealed_len(packet.len() as u64)) {
        return Err(StoreError::Db);
    }
    let chat: ArchivedChat = serde_json::from_slice(packet).map_err(|_| StoreError::Db)?;
    if chat.group_id != group_id {
        return Err(StoreError::Db);
    }
    Ok(chat.messages)
}

struct Budget {
    bytes: u64,
    limit: u64,
}

impl Budget {
    fn add(&mut self, value: &impl Serialize) -> Result<bool, StoreError> {
        serde_json::to_writer(&mut *self, value).map_err(|_| StoreError::Db)?;
        Ok((1..=self.limit).contains(&sealed_len(self.bytes)))
    }

    fn push(
        &mut self,
        chat: &mut ArchivedChat,
        message: ArchivedMessage,
        another_chat: bool,
    ) -> Result<bool, StoreError> {
        if chat.messages.is_empty() {
            self.bytes += u64::from(another_chat);
            if !self.add(chat)? {
                return Ok(false);
            }
        } else {
            self.bytes += 1;
        }
        let fits = self.add(&message)?;
        if fits {
            chat.messages.push(message);
        }
        Ok(fits)
    }
}

impl Write for Budget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Reject expired copies across the whole authenticated archive before any
/// group can stage or merge a duplicate of one of their ids.
pub(crate) fn restore_chats(
    conn: &Connection,
    mut chats: Vec<ArchivedChat>,
    now: u64,
) -> Result<(), StoreError> {
    incoming::discard_expired(conn, &mut chats, now)?;
    for chat in chats {
        if let Some(local) = import_chat_id(conn, &chat.group_id)? {
            merge_chat(conn, &local, &chat)?;
        } else {
            incoming::stage_chat(conn, &chat)?;
        }
    }
    Ok(())
}

/// History can merge only into an ordinary chat with an existing binding.
pub(crate) fn import_chat_id(
    conn: &Connection,
    group_id: &str,
) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT id FROM chats WHERE group_id = ?1 AND kind IN ('person', 'group')
             AND state IN ('active', 'stranded', 'leaving')",
            [group_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// Caller validates the archive and authorizes the local chat against its
/// delivery id, discards expired copies, and holds the transaction through
/// this merge.
pub(crate) fn merge_chat(
    conn: &Connection,
    local_chat_id: &str,
    chat: &ArchivedChat,
) -> Result<(), StoreError> {
    if chat.messages.is_empty() {
        return Ok(());
    }
    let mut floor: i64 = conn.query_row(
        "SELECT coalesce((SELECT min(rowid) FROM messages WHERE rowid < 0), 0)",
        [],
        |row| row.get(0),
    )?;
    let mut insert = conn.prepare_cached(
        "INSERT INTO messages (
             rowid, chat_id, id, mine, text, at, state, sender, reply_to, forwarded,
             edited_at, edit_event, retracted, expires_at, mentions_me
         ) SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15
         WHERE NOT EXISTS (SELECT 1 FROM forgotten WHERE id = ?3)
         ON CONFLICT(chat_id, id) DO NOTHING",
    )?;
    // Allocate backwards so this batch's oldest rows sort first, without
    // touching existing ids, cursors, or the nonnegative read marker.
    for message in chat.messages.iter().rev() {
        let rowid = floor.checked_sub(1).ok_or(StoreError::Db)?;
        let sender = message
            .sender
            .as_deref()
            .map(|key| unb64url(key).ok_or(StoreError::Db))
            .transpose()?;
        let state = if message.mine { "sent" } else { "received" };
        if insert.execute(params![
            rowid,
            local_chat_id,
            message.id,
            message.mine,
            message.text,
            sql_uint(message.at)?,
            state,
            sender,
            message.reply_to,
            message.forwarded,
            message.edited_at.map(sql_uint).transpose()?,
            message.edit_event,
            message.retracted,
            message.expires_at.map(sql_uint).transpose()?,
            message.mentions_me,
        ])? != 0
        {
            floor = rowid;
        } else if message.retracted || message.edited_at.is_some() {
            merge_mutation(conn, local_chat_id, message, sender.as_deref())?;
        }
    }
    Ok(())
}

fn merge_mutation(
    conn: &Connection,
    chat_id: &str,
    archived: &ArchivedMessage,
    sender: Option<&[u8]>,
) -> Result<(), StoreError> {
    let Some(target) = edits::text_target(conn, chat_id, &archived.id)? else {
        return Ok(());
    };
    let current = target.message;
    if current.mine != archived.mine
        || (!current.mine
            && (sender.is_none() || current.sender.as_ref().map(|key| key.as_slice()) != sender))
    {
        return Ok(());
    }
    if archived.retracted {
        edits::retract(conn, chat_id, &archived.id)?;
    } else if let (Some(at), Some(event)) = (archived.edited_at, archived.edit_event.as_deref()) {
        // A portable edit is plain source: it clears any live format until
        // the live copy of the same edit, if it comes, replaces it.
        edits::apply_portable(conn, chat_id, &archived.id, &archived.text, at, event)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "rows_tests.rs"]
pub(crate) mod tests;
