//! Host timeline queries and authenticated Ask answer deliveries inside
//! SQLCipher (ARCHITECTURE.md §6; docs/guidelines/agents.md A1, A4;
//! docs/guidelines/envelopes.md E2).

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::{StoreError, sql_uint};

pub(super) const MIGRATION: &str = r#"
CREATE TABLE host_text_meta (
    chat_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    reply_to TEXT,
    mentions_me INTEGER NOT NULL CHECK (mentions_me IN (0, 1)),
    PRIMARY KEY (chat_id, message_id),
    FOREIGN KEY (chat_id, message_id) REFERENCES messages (chat_id, id) ON DELETE CASCADE
) STRICT;
CREATE TABLE host_answers (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id TEXT NOT NULL,
    ask_id TEXT NOT NULL,
    sender BLOB NOT NULL CHECK (length(sender) = 32),
    from_agent INTEGER NOT NULL CHECK (from_agent IN (0, 1)),
    option INTEGER NOT NULL CHECK (option BETWEEN 0 AND 3),
    sent_at INTEGER NOT NULL CHECK (sent_at > 0),
    event_id TEXT NOT NULL,
    UNIQUE (chat_id, ask_id, sender, from_agent, event_id),
    FOREIGN KEY (chat_id, ask_id) REFERENCES asks (chat_id, message_id) ON DELETE CASCADE
) STRICT;
CREATE INDEX host_answers_by_chat ON host_answers (chat_id);
CREATE INDEX host_rejoins ON messages (chat_id) WHERE system = '{"kind":"rejoined"}';
-- Preserve live row ordering when the newest row is deleted, so an existing
-- wait or read cursor cannot skip the next message. This is not a read marker.
CREATE TABLE message_order_floor (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    value INTEGER NOT NULL
) STRICT;
INSERT INTO message_order_floor (id, value) VALUES (1, 0);
CREATE TRIGGER preserve_live_message_order AFTER DELETE ON messages
WHEN old.rowid > 0 BEGIN
    UPDATE message_order_floor SET value = old.rowid WHERE value < old.rowid;
END;
"#;

pub(super) const VERDICTS_MIGRATION: &str = r#"
CREATE TABLE host_verdicts (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id TEXT NOT NULL REFERENCES chats (id) ON DELETE CASCADE,
    send_id TEXT NOT NULL,
    sent INTEGER NOT NULL CHECK (sent IN (0, 1)),
    event_id TEXT NOT NULL,
    sender BLOB NOT NULL CHECK (length(sender) = 32),
    sent_at INTEGER NOT NULL CHECK (sent_at > 0),
    UNIQUE (chat_id, send_id)
) STRICT;
CREATE INDEX host_verdicts_by_chat ON host_verdicts (chat_id, seq);
-- The persisted allocator preserves old answer cursors, including when their
-- rows were deleted before this migration. Both writers advance it atomically.
CREATE VIEW host_activity_order AS
    SELECT coalesce(max(seq), 0) AS seq FROM sqlite_sequence
    WHERE name IN ('host_answers', 'host_verdicts');
"#;

// Task 37 installed the timeline reply field. Preserve an older host-only
// reply where that field is absent, without changing rowids or tombstones.
pub(super) const TIMELINE_MIGRATION: &str = "
    ALTER TABLE messages ADD COLUMN mentions_me INTEGER NOT NULL DEFAULT 0
        CHECK (mentions_me IN (0, 1));
    UPDATE messages AS m
    SET mentions_me = t.mentions_me, reply_to = coalesce(m.reply_to, t.reply_to)
    FROM host_text_meta t
    WHERE (m.chat_id, m.id) = (t.chat_id, t.message_id);
    DROP TABLE host_text_meta;";

pub(crate) struct Answer<'a> {
    pub chat_id: &'a str,
    pub ask_id: &'a str,
    pub event_id: &'a str,
    pub sender: &'a [u8; 32],
    pub from_agent: bool,
    pub me: &'a [u8; 32],
    pub option: u32,
    pub at: u64,
}

/// Called in the receive transaction after the exact authenticated Answer
/// wins. Only a confirmed vote on this host's own agent Ask can wake it.
pub(crate) fn answer(conn: &Connection, input: Answer<'_>) -> Result<bool, StoreError> {
    if input.sender == input.me {
        return Ok(false);
    }
    Ok(conn.prepare_cached(
        "INSERT INTO host_answers (seq, chat_id, ask_id, sender, from_agent, option, sent_at, event_id)
         SELECT (SELECT seq + 1 FROM host_activity_order),
                v.chat_id, v.ask_id, v.voter, v.from_agent, v.option, v.sent_at, v.event_id
         FROM ask_answers v
         JOIN asks a ON (a.chat_id, a.message_id) = (v.chat_id, v.ask_id)
         WHERE v.chat_id = ?1 AND v.ask_id = ?2 AND v.voter = ?3 AND v.from_agent = ?4
           AND (v.option, v.sent_at, v.event_id) = (?5, ?6, ?7)
           AND a.asker = ?8 AND a.from_agent = 1 AND v.option < json_array_length(a.options)
         ON CONFLICT DO NOTHING",
    )?
    .execute(params![
        input.chat_id,
        input.ask_id,
        input.sender,
        input.from_agent,
        input.option,
        sql_uint(input.at)?,
        input.event_id,
        input.me,
    ])? == 1)
}

pub(crate) fn watermarks(conn: &Connection) -> Result<(i64, i64), StoreError> {
    Ok(conn.query_row(
        "SELECT max(coalesce((SELECT max(rowid) FROM messages WHERE rowid > 0), 0),
                    (SELECT value FROM message_order_floor WHERE id = 1)),
                (SELECT seq FROM host_activity_order)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

pub(crate) fn joined_after(conn: &Connection, chat_id: &str) -> Result<i64, StoreError> {
    Ok(conn
        .prepare_cached(
            r#"SELECT coalesce(max(rowid), 0) FROM messages
           WHERE chat_id = ?1 AND system = '{"kind":"rejoined"}'"#,
        )?
        .query_row([chat_id], |row| row.get(0))?)
}

pub(crate) fn message_visible(
    conn: &Connection,
    chat_id: &str,
    id: &str,
) -> Result<bool, StoreError> {
    let cutoff = joined_after(conn, chat_id)?;
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM messages WHERE chat_id = ?1 AND id = ?2
            AND rowid > ?3 AND system IS NULL)",
        )?
        .query_row(params![chat_id, id, cutoff], |row| row.get(0))?)
}

pub(crate) struct Message {
    pub order: i64,
    pub id: String,
    pub sender: [u8; 32],
    pub at: u64,
    pub text: String,
    pub reply_to: Option<String>,
    pub mentions_me: bool,
    /// The marker of the text's current revision (text.md T5).
    pub text_format: Option<u8>,
}

#[derive(Default)]
pub(crate) struct MessageFilter {
    pub limit: Option<u32>,
    pub mentions_only: bool,
    pub agents_answer_people_only: bool,
}

pub(crate) fn messages(
    conn: &Connection,
    chat_id: &str,
    me: &[u8; 32],
    joined_after: i64,
    since: i64,
    filter: MessageFilter,
) -> Result<Vec<Message>, StoreError> {
    let mut statement = conn.prepare_cached(concat!(
        "SELECT m.rowid, m.id, r.identity, m.at, m.text,
                CASE WHEN target_member.identity IS NOT NULL
                      AND (target.mentions_me = 1
                           OR (NOT ?6 AND (NOT ?7 OR target_member.kind != 'agent'
                                           OR target_member.identity = ?2)))
                     THEN target.id END,
                m.mentions_me, ",
        super::messages::bound_format!(),
        "
         FROM messages m
         JOIN members r ON r.chat_id = m.chat_id
             AND r.identity = CASE WHEN m.mine = 1 THEN ?2 ELSE m.sender END
         LEFT JOIN messages target ON (target.chat_id, target.id) = (m.chat_id, m.reply_to)
             AND target.rowid > ?3 AND target.system IS NULL
         LEFT JOIN members target_member ON target_member.chat_id = target.chat_id
             AND target_member.identity = CASE WHEN target.mine = 1 THEN ?2 ELSE target.sender END
         WHERE m.chat_id = ?1 AND m.rowid > ?4 AND m.system IS NULL
           AND (?5 >= 0 OR (m.mine = 0 AND m.sender != ?2))
           AND (m.mentions_me = 1 OR (NOT ?6 AND (NOT ?7 OR r.kind != 'agent')))
         ORDER BY m.rowid LIMIT ?5",
    ))?;
    let rows = statement.query_map(
        params![
            chat_id,
            me,
            joined_after,
            since.max(joined_after),
            filter.limit.map_or(-1, i64::from),
            filter.mentions_only,
            filter.agents_answer_people_only,
        ],
        |row| {
            Ok(Message {
                order: row.get(0)?,
                id: row.get(1)?,
                sender: row.get(2)?,
                at: row.get::<_, i64>(3)? as u64,
                text: row.get(4)?,
                reply_to: row.get(5)?,
                mentions_me: row.get(6)?,
                text_format: row.get(7)?,
            })
        },
    )?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) struct AnswerDelivery {
    pub seq: i64,
    pub id: String,
    pub sender: [u8; 32],
    pub from_agent: bool,
    pub at: u64,
    pub ask_id: String,
    pub option: String,
}

pub(crate) fn answers(
    conn: &Connection,
    chat_id: &str,
    me: &[u8; 32],
    joined_after: i64,
    since: i64,
) -> Result<Vec<AnswerDelivery>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT v.seq, v.event_id, v.sender, v.from_agent, v.sent_at, v.ask_id,
                json_extract(a.options, '$[' || v.option || ']')
         FROM host_answers v
         JOIN asks a ON (a.chat_id, a.message_id) = (v.chat_id, v.ask_id)
         JOIN messages m ON (m.chat_id, m.id) = (v.chat_id, v.ask_id)
         WHERE v.chat_id = ?1 AND v.seq > ?2 AND m.rowid > ?3 AND a.asker = ?4
         ORDER BY v.seq",
    )?;
    let rows = statement.query_map(params![chat_id, since, joined_after, me], |row| {
        Ok(AnswerDelivery {
            seq: row.get(0)?,
            id: row.get(1)?,
            sender: row.get(2)?,
            from_agent: row.get(3)?,
            at: row.get::<_, i64>(4)? as u64,
            ask_id: row.get(5)?,
            option: row.get(6)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) struct Verdict<'a> {
    pub chat_id: &'a str,
    pub send_id: &'a str,
    pub sent: bool,
    pub event_id: &'a str,
    pub sender: &'a [u8; 32],
    pub at: u64,
}

/// Called after settlement in the transaction that verified the sponsor room.
pub(crate) fn verdict(conn: &Connection, input: Verdict<'_>) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "INSERT INTO host_verdicts (seq, chat_id, send_id, sent, event_id, sender, sent_at)
             SELECT seq + 1, ?1, ?2, ?3, ?4, ?5, ?6 FROM host_activity_order WHERE true
             ON CONFLICT (chat_id, send_id) DO NOTHING",
        )?
        .execute(params![
            input.chat_id,
            input.send_id,
            input.sent,
            input.event_id,
            input.sender,
            sql_uint(input.at)?,
        ])?
        == 1)
}

pub(crate) struct VerdictDelivery {
    pub seq: i64,
    pub id: String,
    pub sender: [u8; 32],
    pub at: u64,
    pub send_id: String,
    pub sent: bool,
}

pub(crate) fn verdicts(
    conn: &Connection,
    chat_id: &str,
    since: i64,
) -> Result<Vec<VerdictDelivery>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT seq, event_id, sender, sent_at, send_id, sent FROM host_verdicts
         WHERE chat_id = ?1 AND seq > ?2 ORDER BY seq",
    )?;
    let rows = statement.query_map(params![chat_id, since], |row| {
        Ok(VerdictDelivery {
            seq: row.get(0)?,
            id: row.get(1)?,
            sender: row.get(2)?,
            at: row.get::<_, i64>(3)? as u64,
            send_id: row.get(4)?,
            sent: row.get(5)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// A departed member's identity and kind remain bound to its historical rows.
pub(crate) fn member(
    conn: &Connection,
    chat_id: &str,
    identity: &[u8; 32],
) -> Result<Option<(Option<String>, bool)>, StoreError> {
    fn member_row(row: &Row<'_>) -> rusqlite::Result<(Option<String>, bool)> {
        Ok((row.get(0)?, row.get(1)?))
    }
    Ok(conn
        .prepare_cached(
            "SELECT name, kind = 'agent' FROM members WHERE chat_id = ?1 AND identity = ?2",
        )?
        .query_row(params![chat_id, identity], member_row)
        .optional()?)
}

#[cfg(test)]
mod tests;
