//! An ordered history pointer is durable before mailbox ACK. Ordinary
//! chat Welcomes may follow it (D2, D12; docs/guidelines/envelopes.md E2).

use std::collections::HashSet;
use std::mem;

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::history::archive::{ArchivedChat, ArchivedMessage};
use crate::store::{StoreError, forgotten, read_optional_uint, sql_uint};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    Waiting,
    Ready,
    Done,
    Failed,
}

pub(crate) struct Incoming {
    pub phase: Phase,
    pub due_at: u64,
}

pub(crate) struct Work {
    pub pointer: String,
    pub packet: Vec<u8>,
}

pub(crate) fn waiting(conn: &Connection, due_at: u64) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO history_in (id, due_at) VALUES (1, ?1)",
        [due_at as i64],
    )?;
    Ok(())
}

/// The first own Welcome tells a joining device who was already there.
/// Later Welcomes must not turn a newly joined device into an older sender.
pub(crate) fn admit(
    conn: &Connection,
    due_at: u64,
    senders: impl IntoIterator<Item = Result<[u8; 32], StoreError>>,
) -> Result<(), StoreError> {
    if conn.execute(
        "UPDATE history_in SET admitted = 1, due_at = max(due_at, ?1) WHERE id = 1 AND NOT admitted",
        [due_at as i64],
    )? == 0
    {
        return Ok(());
    }
    let mut stmt = conn.prepare_cached("INSERT INTO history_senders (leaf_key) VALUES (?1)")?;
    for key in senders {
        stmt.execute([key?])?;
    }
    Ok(())
}

pub(crate) fn state(conn: &Connection) -> Result<Option<Incoming>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT phase, due_at FROM history_in WHERE id = 1",
            [],
            |row| {
                let phase = match row.get_ref(0)?.as_str()? {
                    "waiting" => Phase::Waiting,
                    "ready" => Phase::Ready,
                    "done" => Phase::Done,
                    "failed" => Phase::Failed,
                    _ => return Err(rusqlite::Error::InvalidQuery),
                };
                Ok(Incoming {
                    phase,
                    due_at: row.get::<_, i64>(1)? as u64,
                })
            },
        )
        .optional()?)
}

pub(crate) fn accepts(
    conn: &Connection,
    sender: &[u8; 32],
    blob: &str,
) -> Result<bool, StoreError> {
    Ok(conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM history_in WHERE id = 1 AND phase IN ('waiting', 'failed'))
          AND EXISTS(SELECT 1 FROM history_senders WHERE leaf_key = ?1)
          AND NOT EXISTS(SELECT 1 FROM history_seen WHERE blob_id = ?2)",
    )?.query_row(params![sender, blob], |row| row.get(0))?)
}

pub(crate) fn accept(conn: &Connection, blob: &str, packet: &[u8]) -> Result<(), StoreError> {
    conn.execute("INSERT INTO history_seen (blob_id) VALUES (?1)", [blob])?;
    conn.execute(
        "UPDATE history_in SET phase = 'ready', pointer = ?1, packet = ?2,
         retry_at = 0, retry_delay = 0 WHERE id = 1",
        params![blob, packet],
    )?;
    Ok(())
}

pub(crate) fn work(conn: &Connection, now: u64) -> Result<Option<Work>, StoreError> {
    Ok(conn.query_row(
        "SELECT pointer, packet FROM history_in WHERE id = 1 AND phase = 'ready' AND retry_at <= ?1",
        [now as i64], |row| Ok(Work { pointer: row.get(0)?, packet: row.get(1)? }),
    ).optional()?)
}

pub(crate) fn pending(conn: &Connection, pointer: &str) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM history_in WHERE id = 1 AND phase = 'ready' AND pointer = ?1)",
        [pointer],
        |row| row.get(0),
    )?)
}

pub(crate) fn defer(
    conn: &Connection,
    pointer: &str,
    now: u64,
    delay: u64,
) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE history_in SET retry_at = ?2, retry_delay = ?3
         WHERE id = 1 AND phase = 'ready' AND pointer = ?1",
        params![
            pointer,
            i64::try_from(now.saturating_add(delay)).unwrap_or(i64::MAX),
            i64::try_from(delay).unwrap_or(i64::MAX),
        ],
    )?;
    Ok(())
}

/// Bound a restarted device's wait after a backward wall-clock correction.
pub(crate) fn restore_waits(conn: &Connection, now: u64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE history_in SET retry_at = ?1 + retry_delay
         WHERE id = 1 AND phase = 'ready' AND retry_delay > 0 AND retry_at - ?1 > retry_delay",
        [i64::try_from(now).unwrap_or(i64::MAX)],
    )?;
    Ok(())
}

pub(crate) fn finish(conn: &Connection, pointer: &str, complete: bool) -> Result<bool, StoreError> {
    let phase = if complete { "done" } else { "failed" };
    Ok(conn.execute(
        "UPDATE history_in SET phase = ?2, packet = NULL, retry_at = 0, retry_delay = 0
         WHERE id = 1 AND phase = 'ready' AND pointer = ?1",
        params![pointer, phase],
    )? != 0)
}

// Sibling archives carry their expiry, but an already held row keeps this
// device's own deadline. Record unseen ids so even a later untimed copy dies.
fn remember_expired(conn: &Connection, id: &str, at: i64) -> Result<bool, StoreError> {
    if conn
        .prepare_cached("SELECT 1 FROM messages WHERE id = ?1 AND system IS NULL")?
        .exists([id])?
    {
        return Ok(false);
    }
    forgotten::remember(conn, id, at)
}

pub(crate) fn discard_expired(
    conn: &Connection,
    chats: &mut [ArchivedChat],
    now: u64,
) -> Result<(), StoreError> {
    let mut expired = Vec::new();
    for chat in chats {
        chat.messages.retain_mut(|message| {
            if message.is_expired(now) {
                expired.push(mem::take(&mut message.id));
                false
            } else {
                true
            }
        });
    }
    if !expired.is_empty() {
        let at = sql_uint(now / 1_000)?;
        let mut changed = false;
        for id in expired {
            changed |= remember_expired(conn, &id, at)?;
        }
        if changed {
            prune_forgotten(conn, None)?;
        }
    }
    Ok(())
}

pub(crate) fn next_expiry(conn: &Connection) -> Result<Option<u64>, StoreError> {
    Ok(conn.query_row(
        "SELECT min(expires_at) FROM history_chats WHERE expires_at IS NOT NULL",
        [],
        |row| read_optional_uint(row, 0),
    )?)
}

/// A packet can outlive its first deadline while waiting for a Welcome.
/// Its indexed deadline is a lower bound after other kinds of pruning.
pub(crate) fn expire_staged(conn: &Connection, now: u64) -> Result<(), StoreError> {
    let at = sql_uint(now / 1_000)?;
    let now = sql_uint(now)?;
    let mut due = conn.prepare_cached(
        "SELECT json_extract(m.value, '$.id')
         FROM history_chats h, json_each(CAST(h.packet AS TEXT), '$.messages') m
         WHERE h.expires_at <= ?1 AND json_extract(m.value, '$.expires_at') <= ?1",
    )?;
    let mut changed = false;
    {
        let mut rows = due.query([now])?;
        while let Some(row) = rows.next()? {
            let id = row.get_ref(0)?.as_str().map_err(|_| StoreError::Db)?;
            changed |= remember_expired(conn, id, at)?;
        }
    }
    conn.prepare_cached(
        "UPDATE history_chats AS h
         SET packet = CAST(json_set(CAST(h.packet AS TEXT), '$.messages',
            json((SELECT json_group_array(json(kept.message)) FROM (
                SELECT m.value AS message FROM json_each(CAST(h.packet AS TEXT), '$.messages') m
                WHERE (json_extract(m.value, '$.expires_at') <= ?1) IS NOT TRUE
                ORDER BY m.key
            ) kept))) AS BLOB),
            expires_at = (
                SELECT min(json_extract(m.value, '$.expires_at'))
                FROM json_each(CAST(h.packet AS TEXT), '$.messages') m
                WHERE json_extract(m.value, '$.expires_at') > ?1
            )
         WHERE h.expires_at <= ?1",
    )?
    .execute([now])?;
    if changed {
        prune_forgotten(conn, None)?;
    }
    Ok(())
}

pub(crate) fn stage_chat(conn: &Connection, chat: &ArchivedChat) -> Result<(), StoreError> {
    if chat.messages.is_empty() {
        return Ok(());
    }
    let mut retracted = conn.prepare_cached(
        "SELECT m.id FROM messages m JOIN chats c ON c.id = m.chat_id
         WHERE c.group_id = ?1 AND m.retracted = 1",
    )?;
    let gone = retracted
        .query_map([&chat.group_id], |row| row.get::<_, String>(0))?
        .collect::<Result<HashSet<_>, _>>()?;
    let has_forgotten = conn.query_row("SELECT EXISTS (SELECT 1 FROM forgotten)", [], |row| {
        row.get::<_, bool>(0)
    })?;
    let (bytes, expires_at) = if gone.is_empty() && !has_forgotten {
        (
            serde_json::to_vec(chat),
            chat.messages.iter().filter_map(|msg| msg.expires_at).min(),
        )
    } else {
        #[derive(Serialize)]
        struct Staged<'a> {
            group_id: &'a str,
            messages: Vec<&'a ArchivedMessage>,
        }
        let mut forgotten = conn.prepare_cached("SELECT 1 FROM forgotten WHERE id = ?1")?;
        let mut messages = Vec::new();
        for message in &chat.messages {
            if !gone.contains(&message.id)
                && (!has_forgotten || !forgotten.exists([&message.id])?)
            {
                messages.push(message);
            }
        }
        if messages.is_empty() {
            return Ok(());
        }
        let expires_at = messages.iter().filter_map(|msg| msg.expires_at).min();
        (
            serde_json::to_vec(&Staged {
                group_id: &chat.group_id,
                messages,
            }),
            expires_at,
        )
    };
    let bytes = bytes.map_err(|_| StoreError::Db)?;
    conn.execute(
        "INSERT INTO history_chats (group_id, packet, expires_at) VALUES (?1, ?2, ?3)",
        params![chat.group_id, bytes, expires_at.map(sql_uint).transpose()?],
    )?;
    Ok(())
}

/// Erase pending copies before a Welcome can merge them, whether this archive
/// or the own-group deletion arrived first. Keep the archive's original order.
pub(crate) fn prune_forgotten(conn: &Connection, group: Option<&str>) -> Result<(), StoreError> {
    conn.prepare_cached(
        "UPDATE history_chats AS h SET packet = CAST(json_set(CAST(h.packet AS TEXT), '$.messages',
            json((SELECT json_group_array(json(kept.message)) FROM (
                SELECT m.value AS message FROM json_each(CAST(h.packet AS TEXT), '$.messages') m
                WHERE json_extract(m.value, '$.id') NOT IN (SELECT id FROM forgotten)
                ORDER BY m.key
            ) kept))) AS BLOB)
         WHERE (?1 IS NULL OR h.group_id = ?1)
           AND EXISTS (SELECT 1 FROM forgotten) AND EXISTS (
             SELECT 1 FROM json_each(CAST(h.packet AS TEXT), '$.messages') m
             WHERE json_extract(m.value, '$.id') IN (SELECT id FROM forgotten)
         )",
    )?
    .execute([group])?;
    Ok(())
}

/// A staged packet can outlive the local row's original words. Keep the
/// authoritative tombstone in the timeline and remove its staged duplicate.
pub(crate) fn prune_retracted(
    conn: &Connection,
    group_id: &str,
    message_id: &str,
) -> Result<(), StoreError> {
    conn.prepare_cached(
        "UPDATE history_chats AS h SET packet = CAST(json_set(CAST(h.packet AS TEXT), '$.messages',
             json((SELECT json_group_array(json(kept.message)) FROM (
                 SELECT m.value AS message FROM json_each(CAST(h.packet AS TEXT), '$.messages') m
                 WHERE json_extract(m.value, '$.id') != ?2
                 ORDER BY m.key
             ) kept))) AS BLOB)
         WHERE h.group_id = ?1 AND EXISTS (
             SELECT 1 FROM json_each(CAST(h.packet AS TEXT), '$.messages') m
             WHERE json_extract(m.value, '$.id') = ?2
         )",
    )?
    .execute(params![group_id, message_id])?;
    Ok(())
}

pub(crate) fn take_chat(
    conn: &Connection,
    group: &str,
) -> Result<Option<ArchivedChat>, StoreError> {
    let bytes: Option<Vec<u8>> = conn
        .query_row(
            "DELETE FROM history_chats WHERE group_id = ?1 RETURNING packet",
            [group],
            |row| row.get(0),
        )
        .optional()?;
    bytes
        .map(|bytes| serde_json::from_slice(&bytes).map_err(|_| StoreError::Db))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restoring_retry_waits_clamps_backward_clock_changes() -> Result<(), StoreError> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(crate::store::history::MIGRATION)?;
        waiting(&conn, 0)?;
        accept(&conn, "pending", b"sealed pointer")?;
        defer(&conn, "pending", 100, 9)?;

        restore_waits(&conn, 105)?;
        assert!(work(&conn, 108)?.is_none());
        assert!(work(&conn, 109)?.is_some());

        restore_waits(&conn, 90)?;
        assert!(work(&conn, 98)?.is_none());
        restore_waits(&conn, 102)?;
        assert!(work(&conn, 102)?.is_some());
        Ok(())
    }
}
