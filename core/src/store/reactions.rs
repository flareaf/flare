//! One reaction per authenticated member per message (ARCHITECTURE.md §1,
//! D10; docs/guidelines/envelopes.md E2).

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};

use super::{StoreError, read_uint, sql_uint};

#[derive(Debug, PartialEq, Eq)]
pub struct Count {
    pub emoji: String,
    pub count: u32,
    pub mine: bool,
}

/// A removal keeps its stamp but no emoji, so an older add cannot revive it.
/// The envelope id gives a deterministic tie-break for the same millisecond.
pub fn set(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    reactor: &[u8; 32],
    emoji: Option<&str>,
    at: u64,
    event: &str,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "INSERT INTO reactions (chat_id, message_id, reactor, emoji, at, event)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6 WHERE EXISTS (
                SELECT 1 FROM messages WHERE chat_id = ?1 AND id = ?2 AND system IS NULL
                    AND retracted = 0
             )
             ON CONFLICT(chat_id, message_id, reactor) DO UPDATE
             SET emoji = excluded.emoji, at = excluded.at, event = excluded.event
             WHERE (excluded.at, excluded.event) > (reactions.at, reactions.event)",
        )?
        .execute(params![
            chat_id,
            message_id,
            reactor,
            emoji,
            sql_uint(at)?,
            event
        ])?
        != 0)
}

/// The stamp of the last accepted action, including a removal.
pub fn last_at(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    reactor: &[u8; 32],
) -> Result<Option<u64>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT at FROM reactions WHERE chat_id = ?1 AND message_id = ?2 AND reactor = ?3",
        )?
        .query_row(params![chat_id, message_id, reactor], |row| {
            read_uint(row, 0)
        })
        .optional()?)
}

pub fn counts(
    conn: &Connection,
    chat_id: &str,
    message_ids: &[&str],
    me: &[u8; 32],
) -> Result<HashMap<String, Vec<Count>>, StoreError> {
    let mut counts = HashMap::<_, Vec<_>>::new();
    if message_ids.is_empty() {
        return Ok(counts);
    }
    let ids = serde_json::to_string(message_ids).map_err(|_| StoreError::Db)?;
    let mut query = conn.prepare_cached(
        "SELECT message_id, emoji, count(*), max(reactor = ?3) FROM reactions
         WHERE chat_id = ?1 AND message_id IN (SELECT value FROM json_each(?2)) AND emoji IS NOT NULL
         GROUP BY message_id, emoji ORDER BY message_id, min(at), emoji",
    )?;
    let rows = query.query_map(params![chat_id, ids, me], |row| {
        Ok((
            row.get::<_, String>(0)?,
            Count {
                emoji: row.get(1)?,
                count: row.get(2)?,
                mine: row.get(3)?,
            },
        ))
    })?;
    for row in rows {
        let (id, count) = row?;
        counts.entry(id).or_default().push(count);
    }
    Ok(counts)
}

/// Up to `limit` members who react to one message with `emoji`, oldest
/// reaction first, from `offset`, and whether more follow. The order is
/// total (stamp, envelope id, then member), and a member holds one row per
/// message, so a page never names one twice; a removal keeps no emoji and is
/// never listed. An offset is only meaningful against the same `version`.
/// Read only when someone asks who reacted, never for a timeline page.
pub(crate) fn actors(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    emoji: &str,
    offset: usize,
    limit: usize,
) -> Result<(Vec<[u8; 32]>, bool), StoreError> {
    let mut query = conn.prepare_cached(
        "SELECT reactor FROM reactions
         WHERE chat_id = ?1 AND message_id = ?2 AND emoji = ?3
         ORDER BY at, event, reactor LIMIT ?4 OFFSET ?5",
    )?;
    let fetch = i64::try_from(limit.saturating_add(1)).map_err(|_| StoreError::Db)?;
    let skip = i64::try_from(offset).map_err(|_| StoreError::Db)?;
    let rows = query.query_map(params![chat_id, message_id, emoji, fetch, skip], |row| {
        row.get(0)
    })?;
    let mut page = rows.collect::<Result<Vec<_>, _>>()?;
    let more = page.len() > limit;
    page.truncate(limit);
    Ok((page, more))
}

/// A digest of every reaction row on one message, removals included. Any
/// add, change or removal by anyone changes it, so a continuation issued
/// before such a change can be refused rather than skip or repeat someone.
pub(crate) fn version(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<[u8; 32], StoreError> {
    let mut query = conn.prepare_cached(
        "SELECT reactor, emoji, at, event FROM reactions
         WHERE chat_id = ?1 AND message_id = ?2 ORDER BY reactor",
    )?;
    let mut rows = query.query(params![chat_id, message_id])?;
    let mut bytes = Vec::new();
    while let Some(row) = rows.next()? {
        let reactor: [u8; 32] = row.get(0)?;
        let emoji: Option<String> = row.get(1)?;
        let event: String = row.get(3)?;
        bytes.extend_from_slice(&reactor);
        bytes.extend_from_slice(&read_uint(row, 2)?.to_be_bytes());
        for part in [emoji.as_deref().unwrap_or_default(), event.as_str()] {
            bytes.extend_from_slice(&(part.len() as u64).to_be_bytes());
            bytes.extend_from_slice(part.as_bytes());
        }
    }
    Ok(crate::codec::sha256(&bytes))
}

#[cfg(test)]
mod tests;
