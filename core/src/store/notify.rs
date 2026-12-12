//! This device's lock-screen settings and arrival watermark in SQLCipher
//! (docs/guidelines/envelopes.md E2, E3; wireframes 1.8, 7.5).

use rusqlite::{Connection, params};

use super::StoreError;
use crate::notify::Preview;

pub(super) const MIGRATION: &str = "
CREATE TABLE notification_settings (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    preview TEXT NOT NULL DEFAULT 'name_and_message'
        CHECK (preview IN ('name_and_message', 'name_only', 'new_message')),
    agents INTEGER NOT NULL DEFAULT 1 CHECK (agents IN (0, 1)),
    asked INTEGER NOT NULL DEFAULT 0 CHECK (asked IN (0, 1)),
    notified_order INTEGER NOT NULL DEFAULT 0 CHECK (notified_order >= 0)
) STRICT;
INSERT INTO notification_settings (id) VALUES (1);";

pub(crate) struct Row {
    pub preview: Preview,
    pub agents: bool,
    pub asked: bool,
    pub notified_order: i64,
}

pub(crate) fn get(conn: &Connection) -> Result<Row, StoreError> {
    let (preview, agents, asked, notified_order): (String, bool, bool, i64) = conn
        .prepare_cached(
            "SELECT preview, agents, asked, notified_order FROM notification_settings WHERE id = 1",
        )?
        .query_row([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
    let preview = match preview.as_str() {
        "name_and_message" => Preview::NameAndMessage,
        "name_only" => Preview::NameOnly,
        "new_message" => Preview::NewMessage,
        _ => return Err(StoreError::Db),
    };
    Ok(Row {
        preview,
        agents,
        asked,
        notified_order,
    })
}

pub(crate) fn set_preview_agents(
    conn: &Connection,
    preview: Preview,
    agents: bool,
) -> Result<(), StoreError> {
    let preview = match preview {
        Preview::NameAndMessage => "name_and_message",
        Preview::NameOnly => "name_only",
        Preview::NewMessage => "new_message",
    };
    conn.execute(
        "UPDATE notification_settings SET preview = ?1, agents = ?2 WHERE id = 1",
        params![preview, agents],
    )?;
    Ok(())
}

pub(crate) fn set_asked(conn: &Connection) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE notification_settings SET asked = 1 WHERE id = 1",
        [],
    )?;
    Ok(())
}

pub(crate) fn set_notified(conn: &Connection, order: i64) -> Result<(), StoreError> {
    conn.prepare_cached(
        "UPDATE notification_settings SET notified_order = max(notified_order, ?1) WHERE id = 1",
    )?
    .execute([order])?;
    Ok(())
}

pub(crate) fn arrival_bounds(conn: &Connection) -> Result<(i64, i64), StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT max(coalesce((SELECT max(rowid) FROM messages WHERE rowid > 0), 0),
                    (SELECT value FROM message_order_floor WHERE id = 1)),
                coalesce((SELECT max(rowid) FROM held_sends), 0)",
        )?
        .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))?)
}

pub(crate) fn unread_total(conn: &Connection) -> Result<u32, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT count(*) FROM messages m JOIN chats c ON c.id = m.chat_id
         WHERE m.mine = 0 AND m.rowid > c.read_rowid
           AND (m.system IS NULL OR json_extract(m.system, '$.kind') = 'call_missed')
           AND c.group_id IS NOT NULL AND c.state != 'superseded' AND c.kind != 'own'
           AND (c.kind != 'agent' OR EXISTS (
                SELECT 1 FROM members WHERE chat_id = c.id AND kind = 'agent'))",
        )?
        .query_row([], |row| row.get(0))?)
}
