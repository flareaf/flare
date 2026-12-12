//! Sponsor-only hold previews and versioned agent settings in SQLCipher
//! (ARCHITECTURE.md §6; docs/guidelines/envelopes.md E2, E3).

mod review;

pub(super) use review::REVIEW_MIGRATION;
pub(crate) use review::{review_arrived, stored_copy};

use rusqlite::{Connection, OptionalExtension, params};

use super::{StoreError, sql_uint};
use crate::codec::new_id;
use crate::outcome::{AgentChatSetting, HeldContent, HeldReview, NeedsYouItem};

#[cfg(test)]
mod tests;

pub(super) const MIGRATION: &str = "CREATE TABLE held_sends (
    private_chat TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    host_id TEXT NOT NULL,
    local_id TEXT UNIQUE,
    target_chat TEXT REFERENCES chats(id) ON DELETE CASCADE,
    preview TEXT,
    at INTEGER CHECK (at >= 0),
    send INTEGER CHECK (send IN (0, 1)),
    PRIMARY KEY (private_chat, host_id),
    CHECK ((send IS NULL AND local_id IS NOT NULL AND target_chat IS NOT NULL
            AND preview IS NOT NULL AND at IS NOT NULL)
        OR (send IS NOT NULL AND target_chat IS NULL AND preview IS NULL AND at IS NULL))
);
CREATE INDEX open_held_sends ON held_sends (at DESC, local_id) WHERE send IS NULL;
CREATE TABLE agent_settings_sent (
    agent_key BLOB NOT NULL REFERENCES agents(agent_key) ON DELETE CASCADE,
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    send_without_asking INTEGER NOT NULL CHECK (send_without_asking IN (0, 1)),
    without_asking_until INTEGER CHECK (without_asking_until >= 0),
    mentions_only INTEGER NOT NULL CHECK (mentions_only IN (0, 1)),
    at INTEGER NOT NULL CHECK (at >= 0),
    event_id TEXT NOT NULL,
    PRIMARY KEY (agent_key, chat_id)
);";

pub(crate) struct Hold<'a> {
    pub private_chat: &'a str,
    pub host_id: &'a str,
    pub target_chat: &'a str,
    pub content: &'a HeldContent,
    pub at: u64,
}

pub(crate) fn open(conn: &Connection, hold: Hold<'_>) -> Result<bool, StoreError> {
    let preview = serde_json::to_string(hold.content).map_err(|_| StoreError::Db)?;
    let opened =
        conn.prepare_cached(
            "INSERT INTO held_sends (private_chat, host_id, local_id, target_chat, preview, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT (private_chat, host_id) DO NOTHING",
        )?
        .execute(params![
            hold.private_chat,
            hold.host_id,
            new_id(),
            hold.target_chat,
            preview,
            sql_uint(hold.at)?,
        ])? != 0;
    if opened {
        // Its review copy may have arrived first.
        review::link(conn, hold.private_chat, hold.host_id)?;
    }
    Ok(opened)
}

pub(crate) struct OpenHold {
    pub private_chat: String,
    pub host_id: String,
    pub target_chat: String,
    pub content: HeldContent,
}

pub(crate) fn by_local_id(
    conn: &Connection,
    local_id: &str,
) -> Result<Option<OpenHold>, StoreError> {
    let fields = conn
        .prepare_cached(
            "SELECT private_chat, host_id, target_chat, preview FROM held_sends
             WHERE local_id = ?1 AND send IS NULL",
        )?
        .query_row([local_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .optional()?;
    fields
        .map(|(private_chat, host_id, target_chat, preview)| {
            let content = serde_json::from_str(&preview).map_err(|_| StoreError::Db)?;
            Ok(OpenHold {
                private_chat,
                host_id,
                target_chat,
                content,
            })
        })
        .transpose()
}

/// Called only after authenticating the human sponsor in the exact private
/// room. A sibling that has not received the hold yet still records its end.
pub(crate) fn settle(
    conn: &Connection,
    private_chat: &str,
    host_id: &str,
    send: bool,
) -> Result<bool, StoreError> {
    let local_id: Option<String> = conn
        .prepare_cached(
            "INSERT INTO held_sends (private_chat, host_id, send) VALUES (?1, ?2, ?3)
             ON CONFLICT (private_chat, host_id) DO UPDATE SET
                 send = excluded.send, target_chat = NULL, preview = NULL, at = NULL,
                 review_message = NULL
             WHERE held_sends.send IS NULL
             RETURNING local_id",
        )?
        .query_row(params![private_chat, host_id, send], |row| row.get(0))
        .optional()?
        .flatten();
    review::forget(conn, private_chat, host_id)?;
    Ok(local_id.is_some())
}

pub(crate) fn has_open_for(conn: &Connection, chat: &str) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM held_sends WHERE send IS NULL
            AND (private_chat = ?1 OR target_chat = ?1))",
        )?
        .query_row([chat], |row| row.get(0))?)
}

pub(crate) fn needing(
    conn: &Connection,
    me: &[u8; 32],
    limit: usize,
    after: i64,
) -> Result<Vec<NeedsYouItem>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT h.local_id, a.id, a.label, target.id,
                coalesce(target.name, contact.name, target.name_from_invite),
                h.preview, h.at, private.id,
                (SELECT m.id FROM messages m WHERE m.chat_id = private.id AND m.id = h.review_message)
         FROM held_sends h
         JOIN chats private ON private.id = h.private_chat
         JOIN agents a ON a.chat_id = private.id AND a.agent_key = private.peer_identity
         JOIN chats target ON target.id = h.target_chat
         LEFT JOIN contacts contact ON contact.identity = target.peer_identity AND contact.removed = 0
         WHERE h.send IS NULL AND a.state = 'active' AND a.expires_at > ?3
           AND h.rowid > ?4
           AND private.kind = 'agent' AND private.state = 'active' AND private.can_post
           AND private.group_id IS NOT NULL
           AND target.kind IN ('person', 'group') AND target.state = 'active'
           AND target.group_id IS NOT NULL
           AND EXISTS (SELECT 1 FROM members WHERE chat_id = private.id AND identity = ?1
                       AND kind = 'person' AND left_at IS NULL)
           AND EXISTS (SELECT 1 FROM members WHERE chat_id = private.id AND identity = a.agent_key
                       AND kind = 'agent' AND left_at IS NULL)
         ORDER BY h.at DESC, h.local_id LIMIT ?2",
    )?;
    let mut rows = stmt.query(params![
        me,
        i64::try_from(limit).map_err(|_| StoreError::Db)?,
        sql_uint(crate::clock::unix_seconds())?,
        after,
    ])?;
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        let preview: String = row.get(5)?;
        let review = match row.get::<_, Option<String>>(8)? {
            Some(message_id) => Some(HeldReview {
                chat_id: row.get(7)?,
                message_id,
            }),
            None => None,
        };
        items.push(NeedsYouItem::HeldSend {
            send_id: row.get(0)?,
            agent_id: row.get(1)?,
            agent_label: row.get(2)?,
            chat_id: row.get(3)?,
            chat_name: row.get(4)?,
            content: serde_json::from_str(&preview).map_err(|_| StoreError::Db)?,
            at: row.get::<_, i64>(6)? as u64,
            review,
        });
    }
    Ok(items)
}

pub(crate) fn visible_chat_id(
    conn: &Connection,
    mls_group_id: &[u8],
) -> Result<Option<String>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT id FROM chats WHERE mls_group_id = ?1 AND group_id IS NOT NULL
             AND state = 'active' AND kind IN ('person', 'group')",
        )?
        .query_row([mls_group_id], |row| row.get(0))
        .optional()?)
}

pub(crate) struct SettingWrite<'a> {
    pub agent: &'a [u8; 32],
    pub chat: &'a str,
    pub setting: &'a AgentChatSetting,
    pub at: u64,
    pub id: &'a str,
}

pub(crate) fn setting_put(conn: &Connection, write: SettingWrite<'_>) -> Result<bool, StoreError> {
    let setting = write.setting;
    Ok(conn
        .prepare_cached(
            "INSERT INTO agent_settings_sent
                (agent_key, chat_id, send_without_asking, without_asking_until, mentions_only, at, event_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (agent_key, chat_id) DO UPDATE SET
                send_without_asking = excluded.send_without_asking,
                without_asking_until = excluded.without_asking_until, mentions_only = excluded.mentions_only,
                at = excluded.at, event_id = excluded.event_id
             WHERE (excluded.at, excluded.event_id) > (agent_settings_sent.at, agent_settings_sent.event_id)",
        )?
        .execute(params![
            write.agent,
            write.chat,
            setting.send_without_asking,
            setting.without_asking_until.map(sql_uint).transpose()?,
            setting.mentions_only,
            sql_uint(write.at)?,
            write.id,
        ])?
        != 0)
}

pub(crate) fn setting_get(
    conn: &Connection,
    agent: &[u8; 32],
    chat_id: &str,
) -> Result<Option<(AgentChatSetting, u64)>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT send_without_asking, without_asking_until, mentions_only, at
             FROM agent_settings_sent WHERE agent_key = ?1 AND chat_id = ?2",
        )?
        .query_row(params![agent, chat_id], |row| {
            Ok((
                AgentChatSetting {
                    send_without_asking: row.get(0)?,
                    without_asking_until: row.get::<_, Option<i64>>(1)?.map(|value| value as u64),
                    mentions_only: row.get(2)?,
                },
                row.get::<_, i64>(3)? as u64,
            ))
        })
        .optional()?)
}
