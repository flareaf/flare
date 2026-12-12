//! Device-local erasure and replay protection (ARCHITECTURE.md D5;
//! docs/guidelines/envelopes.md E2; docs/guidelines/delivery.md D2).

use std::collections::BTreeMap;

use rusqlite::{Connection, params};

use super::{StoreError, history::incoming, outbox, sql_uint};

pub(super) const MIGRATION: &str = "
    ALTER TABLE messages ADD COLUMN reply_to TEXT;
    ALTER TABLE messages ADD COLUMN forwarded INTEGER NOT NULL DEFAULT 0;
    CREATE INDEX user_messages_by_id ON messages (id) WHERE system IS NULL;
    CREATE TABLE outbox_without_agents (
        seq INTEGER PRIMARY KEY REFERENCES outbox(seq) ON DELETE CASCADE
    );
    CREATE TABLE reactions (
        chat_id TEXT NOT NULL,
        message_id TEXT NOT NULL,
        reactor BLOB NOT NULL CHECK (length(reactor) = 32),
        emoji TEXT,
        at INTEGER NOT NULL,
        event TEXT NOT NULL,
        PRIMARY KEY (chat_id, message_id, reactor),
        FOREIGN KEY (chat_id, message_id) REFERENCES messages (chat_id, id) ON DELETE CASCADE
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE forgotten (id TEXT PRIMARY KEY NOT NULL, at INTEGER NOT NULL) STRICT, WITHOUT ROWID;";

/// Local deletion is scoped to existing user messages in the selected chat.
/// The caller saves the removals alongside the own-group update in one transaction.
pub fn forget(
    conn: &Connection,
    chat_id: &str,
    ids: &[String],
    at: u64,
) -> Result<Vec<String>, StoreError> {
    let at = sql_uint(at)?;
    let mut delete = conn
        .prepare_cached("DELETE FROM messages WHERE chat_id = ?1 AND id = ?2 AND system IS NULL")?;
    let mut removed = Vec::new();
    for id in ids {
        if delete.execute(params![chat_id, id])? != 0 {
            remember(conn, id, at)?;
            cancel_send(conn, chat_id, id)?;
            removed.push(id.clone());
        }
    }
    if !removed.is_empty() {
        incoming::prune_forgotten(conn, None)?;
    }
    Ok(removed)
}

/// Only an authenticated sibling may forget globally, including before its
/// message reaches this device. Keep events in chat order, ids in input order.
pub fn forget_anywhere(
    conn: &Connection,
    ids: &[String],
    at: u64,
) -> Result<Vec<(String, Vec<String>)>, StoreError> {
    let at = sql_uint(at)?;
    let mut delete = conn.prepare_cached(
        "DELETE FROM messages WHERE id = ?1 AND system IS NULL RETURNING chat_id",
    )?;
    let mut removed = BTreeMap::<_, Vec<_>>::new();
    let mut changed = false;
    for id in ids {
        changed |= remember(conn, id, at)?;
        let chats = delete.query_map([id], |row| row.get::<_, String>(0))?;
        for chat in chats {
            let chat = chat?;
            cancel_send(conn, &chat, id)?;
            removed.entry(chat).or_default().push(id.clone());
        }
    }
    if changed {
        incoming::prune_forgotten(conn, None)?;
    }
    Ok(removed.into_iter().collect())
}

pub(crate) fn remember(conn: &Connection, id: &str, at: i64) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached("INSERT INTO forgotten (id, at) VALUES (?1, ?2) ON CONFLICT DO NOTHING")?
        .execute(params![id, at])?
        != 0)
}

fn cancel_send(conn: &Connection, chat: &str, id: &str) -> Result<(), StoreError> {
    conn.prepare_cached("DELETE FROM outbox WHERE chat_id = ?1 AND message_id = ?2")?
        .execute(params![chat, id])?;
    outbox::cancel_targeted_actions(conn, chat, id, true)
}

#[cfg(test)]
mod tests;
