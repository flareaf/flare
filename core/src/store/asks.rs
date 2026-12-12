//! Ask metadata and the latest answer per authenticated member key, inside
//! SQLCipher (docs/guidelines/envelopes.md E2; ARCHITECTURE.md §6; Q3).

use rusqlite::{Connection, OptionalExtension, Row, params, types::Type};

use super::{StoreError, messages, sql_uint};
use crate::content::{Body, Envelope};

pub(super) const MIGRATION: &str = "CREATE TABLE asks (
    chat_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    asker BLOB NOT NULL CHECK (length(asker) = 32),
    from_agent INTEGER NOT NULL CHECK (from_agent IN (0, 1)),
    options TEXT NOT NULL,
    at INTEGER NOT NULL CHECK (at >= 0),
    PRIMARY KEY (chat_id, message_id),
    FOREIGN KEY (chat_id, message_id) REFERENCES messages (chat_id, id) ON DELETE CASCADE
) STRICT;
CREATE INDEX asks_recent ON asks (at DESC, chat_id, message_id);
CREATE TABLE ask_answers (
    chat_id TEXT NOT NULL,
    ask_id TEXT NOT NULL,
    voter BLOB NOT NULL CHECK (length(voter) = 32),
    from_agent INTEGER NOT NULL CHECK (from_agent IN (0, 1)),
    option INTEGER NOT NULL CHECK (option BETWEEN 0 AND 3),
    sent_at INTEGER NOT NULL CHECK (sent_at > 0),
    event_id TEXT NOT NULL,
    PRIMARY KEY (chat_id, ask_id, voter, from_agent),
    FOREIGN KEY (chat_id, ask_id) REFERENCES asks (chat_id, message_id) ON DELETE CASCADE
) STRICT;
CREATE TABLE ask_pending_answers (
    chat_id TEXT NOT NULL,
    ask_id TEXT NOT NULL,
    voter BLOB NOT NULL CHECK (length(voter) = 32),
    option INTEGER NOT NULL CHECK (option BETWEEN 0 AND 3),
    sent_at INTEGER NOT NULL CHECK (sent_at > 0),
    event_id TEXT NOT NULL,
    PRIMARY KEY (chat_id, ask_id, voter, event_id),
    FOREIGN KEY (chat_id, ask_id) REFERENCES asks (chat_id, message_id) ON DELETE CASCADE
) STRICT;
CREATE VIEW ask_answer_versions AS
    SELECT chat_id, ask_id, voter, from_agent, option, sent_at, event_id, 0 AS pending FROM ask_answers
    UNION ALL
    SELECT chat_id, ask_id, voter, 0, option, sent_at, event_id, 1 FROM ask_pending_answers;";

pub(crate) struct Ask {
    pub asker: [u8; 32],
    pub from_agent: bool,
    pub question: String,
    pub options: Vec<String>,
    pub at: u64,
}

pub(crate) fn insert(
    conn: &Connection,
    chat_id: &str,
    message: &messages::Message,
    asker: &[u8; 32],
    from_agent: bool,
    options: &[String],
) -> Result<(), StoreError> {
    let options = serde_json::to_string(options).map_err(|_| StoreError::Db)?;
    conn.prepare_cached(
        "INSERT INTO asks (chat_id, message_id, asker, from_agent, options, at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        chat_id,
        message.id,
        asker,
        from_agent,
        options,
        sql_uint(message.at)?,
    ])?;
    Ok(())
}

fn options(row: &Row<'_>, index: usize) -> rusqlite::Result<Vec<String>> {
    serde_json::from_str(row.get_ref(index)?.as_str()?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
    })
}

pub(crate) fn get(conn: &Connection, chat_id: &str, id: &str) -> Result<Option<Ask>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT a.asker, a.from_agent, msg.text, a.options, a.at
             FROM asks a JOIN messages msg ON (msg.chat_id, msg.id) = (a.chat_id, a.message_id)
             WHERE a.chat_id = ?1 AND a.message_id = ?2",
        )?
        .query_row(params![chat_id, id], |row| {
            Ok(Ask {
                asker: row.get(0)?,
                from_agent: row.get(1)?,
                question: row.get(2)?,
                options: options(row, 3)?,
                at: row.get::<_, i64>(4)? as u64,
            })
        })
        .optional()?)
}

pub(crate) fn has_asks(conn: &Connection, chat_id: &str) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM asks WHERE chat_id = ?1)")?
        .query_row([chat_id], |row| row.get(0))?)
}

pub(crate) struct Answer {
    pub option: u32,
    pub sent_at: u64,
    pub event_id: String,
}

impl Answer {
    pub(crate) fn version(&self) -> (u64, &str) {
        (self.sent_at, &self.event_id)
    }
}

pub(crate) fn prior(
    conn: &Connection,
    chat_id: &str,
    ask_id: &str,
    voter: &[u8; 32],
    from_agent: bool,
) -> Result<Option<Answer>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT option, sent_at, event_id FROM ask_answer_versions
             WHERE chat_id = ?1 AND ask_id = ?2 AND voter = ?3 AND from_agent = ?4
             ORDER BY sent_at DESC, event_id DESC, pending LIMIT 1",
        )?
        .query_row(params![chat_id, ask_id, voter, from_agent], |row| {
            Ok(Answer {
                option: row.get(0)?,
                sent_at: row.get::<_, i64>(1)? as u64,
                event_id: row.get(2)?,
            })
        })
        .optional()?)
}

/// Whether this person's newest answer to `ask_id` is one the chat
/// confirmed: a durable row, with no newer answer of theirs still waiting
/// to send. A pending, failed or absent answer is not settled.
pub(crate) fn settled_mine(
    conn: &Connection,
    chat_id: &str,
    ask_id: &str,
    me: &[u8; 32],
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT NOT pending FROM ask_answer_versions
             WHERE chat_id = ?1 AND ask_id = ?2 AND voter = ?3 AND from_agent = 0
             ORDER BY sent_at DESC, event_id DESC, pending LIMIT 1",
        )?
        .query_row(params![chat_id, ask_id, me], |row| row.get(0))
        .optional()?
        .unwrap_or(false))
}

/// A duplicated or reordered envelope cannot replace the winning choice.
pub(crate) fn answer(
    conn: &Connection,
    chat_id: &str,
    ask_id: &str,
    voter: &[u8; 32],
    from_agent: bool,
    answer: &Answer,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "INSERT INTO ask_answers (chat_id, ask_id, voter, from_agent, option, sent_at, event_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (chat_id, ask_id, voter, from_agent) DO UPDATE SET
               option = excluded.option, sent_at = excluded.sent_at, event_id = excluded.event_id
             WHERE (excluded.sent_at, excluded.event_id) > (sent_at, event_id)",
        )?
        .execute(params![
            chat_id,
            ask_id,
            voter,
            from_agent,
            answer.option,
            sql_uint(answer.sent_at)?,
            answer.event_id,
        ])?
        == 1)
}

pub(crate) fn queue_answer(
    conn: &Connection,
    chat_id: &str,
    ask_id: &str,
    voter: &[u8; 32],
    answer: &Answer,
) -> Result<(), StoreError> {
    conn.prepare_cached(
        "INSERT INTO ask_pending_answers (chat_id, ask_id, voter, option, sent_at, event_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        chat_id,
        ask_id,
        voter,
        answer.option,
        sql_uint(answer.sent_at)?,
        answer.event_id,
    ])?;
    Ok(())
}

/// A successful send preserves the projected choice. An unsent answer is
/// removed by exact version, revealing the next newest local or shared choice.
/// The caller settles the outbox in this same transaction. Answers the ask
/// whose card changed, with whether its Needs you item did: a revealed
/// choice, or a settled answer that may now (or no longer) be minimized.
pub(crate) fn settle_answer(
    conn: &Connection,
    chat_id: &str,
    voter: &[u8; 32],
    envelope: &Envelope,
    sent: bool,
) -> Result<Option<(String, bool)>, StoreError> {
    let Body::AskAnswer { ask, option } = &envelope.body else {
        return Ok(None);
    };
    let settled = settled_mine(conn, chat_id, ask, voter)?;
    let removed = conn
        .prepare_cached(
            "DELETE FROM ask_pending_answers
             WHERE chat_id = ?1 AND ask_id = ?2 AND voter = ?3 AND event_id = ?4
                   AND option = ?5 AND sent_at = ?6",
        )?
        .execute(params![
            chat_id,
            ask,
            voter,
            envelope.id,
            option,
            sql_uint(envelope.sent_at)?,
        ])?;
    if removed == 0 {
        return Ok(None);
    }
    let chosen = if sent {
        answer(
            conn,
            chat_id,
            ask,
            voter,
            false,
            &Answer {
                option: *option,
                sent_at: envelope.sent_at,
                event_id: envelope.id.clone(),
            },
        )?;
        false
    } else {
        let remaining = prior(conn, chat_id, ask, voter, false)?;
        remaining.is_none_or(|other| {
            (envelope.sent_at, envelope.id.as_str()) > other.version() && other.option != *option
        })
    };
    let compaction = settled != settled_mine(conn, chat_id, ask, voter)?;
    Ok((chosen || compaction).then(|| (ask.clone(), chosen)))
}

/// A departed chat loses unsent choices, not its confirmed answer history.
pub(crate) fn cancel_pending_for_chat(
    conn: &Connection,
    chat_id: &str,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached("DELETE FROM ask_pending_answers WHERE chat_id = ?1")?
        .execute([chat_id])?
        != 0)
}

pub(crate) struct ShownAnswer {
    pub mine: bool,
    pub name: Option<String>,
    pub option: u32,
}

pub(crate) fn each_answer(
    conn: &Connection,
    chat_id: &str,
    ask_id: &str,
    me: &[u8; 32],
    mut show: impl FnMut(ShownAnswer),
) -> Result<(), StoreError> {
    let mut statement = conn.prepare_cached(
        "WITH ranked AS (
            SELECT voter, from_agent, option, row_number() OVER (
                PARTITION BY voter, from_agent ORDER BY sent_at DESC, event_id DESC, pending
            ) AS position
            FROM ask_answer_versions WHERE chat_id = ?1 AND ask_id = ?2
         )
         SELECT NOT a.from_agent AND a.voter = ?3, coalesce(own.name,
            CASE WHEN c.kind = 'person' AND c.peer_identity = a.voter
                AND NOT a.from_agent THEN coalesce(c.name, p.name, c.name_from_invite) END,
            m.name, p.name), a.option
         FROM ranked a JOIN chats c ON c.id = ?1
         LEFT JOIN members m ON m.chat_id = c.id AND m.identity = a.voter
             AND (m.kind = 'agent') = a.from_agent
         LEFT JOIN contacts p ON p.identity = a.voter AND NOT p.removed AND NOT a.from_agent
         LEFT JOIN account own ON own.id = 1 AND a.voter = ?3 AND NOT a.from_agent
         WHERE a.position = 1 ORDER BY a.voter, a.from_agent",
    )?;
    let rows = statement.query_map(params![chat_id, ask_id, me], |row| {
        Ok(ShownAnswer {
            mine: row.get(0)?,
            name: row.get(1)?,
            option: row.get(2)?,
        })
    })?;
    for row in rows {
        show(row?);
    }
    Ok(())
}

pub(crate) struct Needed {
    pub id: String,
    pub chat_id: String,
    pub from_name: Option<String>,
    pub from_agent: bool,
    pub question: String,
    pub options: Vec<String>,
    pub at: u64,
}

pub(crate) fn needing(
    conn: &Connection,
    me: &[u8; 32],
    since: u64,
    now: u64,
    limit: usize,
    after: i64,
) -> Result<Vec<Needed>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT a.message_id, a.chat_id, coalesce(
            CASE WHEN c.kind = 'person' AND c.peer_identity = a.asker
                AND NOT a.from_agent THEN coalesce(c.name, p.name, c.name_from_invite) END,
            m.name, p.name), a.from_agent, msg.text, a.options, a.at
         FROM asks a JOIN chats c ON c.id = a.chat_id
         JOIN messages msg ON (msg.chat_id, msg.id) = (a.chat_id, a.message_id)
         LEFT JOIN members m ON m.chat_id = a.chat_id AND m.identity = a.asker
             AND (m.kind = 'agent') = a.from_agent
         LEFT JOIN contacts p ON p.identity = a.asker AND NOT p.removed AND NOT a.from_agent
         WHERE msg.rowid > ?5 AND a.at BETWEEN ?2 AND ?3 AND c.state = 'active' AND c.kind != 'own'
             AND (a.from_agent OR a.asker != ?1) AND NOT EXISTS (
               SELECT 1 FROM ask_answer_versions v
               WHERE (v.chat_id, v.ask_id, v.voter, v.from_agent) = (a.chat_id, a.message_id, ?1, 0))
         ORDER BY a.at DESC, a.chat_id, a.message_id LIMIT ?4",
    )?;
    let limit = i64::try_from(limit).map_err(|_| StoreError::Db)?;
    Ok(statement
        .query_map(
            params![me, sql_uint(since)?, sql_uint(now)?, limit, after],
            |row| {
                Ok(Needed {
                    id: row.get(0)?,
                    chat_id: row.get(1)?,
                    from_name: row.get(2)?,
                    from_agent: row.get(3)?,
                    question: row.get(4)?,
                    options: options(row, 5)?,
                    at: row.get::<_, i64>(6)? as u64,
                })
            },
        )?
        .collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests;
