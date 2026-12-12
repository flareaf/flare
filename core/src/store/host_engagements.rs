//! The engagement events an agent host owes its harness: each state once
//! per engagement, numbered in the activity order answers and verdicts
//! share, and how far its harnesses have been handed them, kept across
//! restarts (ARCHITECTURE.md §6; docs/guidelines/agents.md A8–A10;
//! docs/guidelines/envelopes.md E7).

use rusqlite::{Connection, Row, params};

use super::{StoreError, read_uint, sql_uint};
use crate::agents::host::HostEngagementState;
use crate::codec::new_id;

pub(super) const MIGRATION: &str = r#"
CREATE TABLE host_engagement_events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id TEXT NOT NULL,
    request_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN
        ('ready', 'refused', 'joined', 'declined', 'expired', 'done', 'closed')),
    mls_id BLOB,
    chat_id TEXT,
    link TEXT,
    by_name TEXT,
    at INTEGER NOT NULL CHECK (at >= 0),
    UNIQUE (request_id, state)
) STRICT;
CREATE TABLE host_engagement_seen (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    seq INTEGER NOT NULL
) STRICT;
INSERT INTO host_engagement_seen (id, seq) VALUES (1, 0);
DROP VIEW host_activity_order;
CREATE VIEW host_activity_order AS
    SELECT coalesce(max(seq), 0) AS seq FROM sqlite_sequence
    WHERE name IN ('host_answers', 'host_verdicts', 'host_engagement_events');
"#;

/// One event to record.
pub(crate) struct New<'a> {
    pub request_id: &'a str,
    pub state: HostEngagementState,
    pub mls_id: Option<&'a [u8]>,
    pub chat_id: Option<&'a str>,
    pub link: Option<&'a str>,
    pub by: Option<&'a str>,
    /// Unix milliseconds.
    pub at: u64,
}

/// Records the event unless this engagement already reached that state;
/// `true` when it is new.
pub(crate) fn record(conn: &Connection, event: &New<'_>) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "INSERT INTO host_engagement_events
                 (seq, event_id, request_id, state, mls_id, chat_id, link, by_name, at)
             SELECT seq + 1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8 FROM host_activity_order WHERE true
             ON CONFLICT (request_id, state) DO NOTHING",
        )?
        .execute(params![
            new_id(),
            event.request_id,
            event.state.as_str(),
            event.mls_id,
            event.chat_id,
            event.link,
            event.by,
            sql_uint(event.at)?,
        ])?
        == 1)
}

/// Whether the engagement reached `state` already.
pub(crate) fn reached(
    conn: &Connection,
    request_id: &str,
    state: HostEngagementState,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM host_engagement_events
             WHERE request_id = ?1 AND state = ?2)",
        )?
        .query_row(params![request_id, state.as_str()], |row| row.get(0))?)
}

pub(crate) struct Event {
    pub seq: i64,
    pub event_id: String,
    pub request_id: String,
    pub state: HostEngagementState,
    pub mls_id: Option<Vec<u8>>,
    pub chat_id: Option<String>,
    pub link: Option<String>,
    pub by: Option<String>,
    pub at: u64,
}

const SELECT: &str = "SELECT seq, event_id, request_id, state, mls_id, chat_id, link, by_name, at
    FROM host_engagement_events";

fn event(row: &Row<'_>) -> rusqlite::Result<Option<Event>> {
    let Some(state) = HostEngagementState::parse(&row.get::<_, String>(3)?) else {
        return Ok(None);
    };
    Ok(Some(Event {
        seq: row.get(0)?,
        event_id: row.get(1)?,
        request_id: row.get(2)?,
        state,
        mls_id: row.get(4)?,
        chat_id: row.get(5)?,
        link: row.get(6)?,
        by: row.get(7)?,
        at: read_uint(row, 8)?,
    }))
}

/// Events after `since`, oldest first.
pub(crate) fn since(conn: &Connection, since: i64) -> Result<Vec<Event>, StoreError> {
    let mut statement = conn.prepare_cached(&format!("{SELECT} WHERE seq > ?1 ORDER BY seq"))?;
    let rows = statement.query_map([since], event)?;
    let mut out = Vec::new();
    for row in rows {
        out.extend(row?);
    }
    Ok(out)
}

/// The newest event of each engagement.
pub(crate) fn latest(conn: &Connection) -> Result<Vec<Event>, StoreError> {
    let mut statement = conn.prepare_cached(&format!(
        "{SELECT} WHERE seq IN (SELECT max(seq) FROM host_engagement_events GROUP BY request_id)"
    ))?;
    let rows = statement.query_map([], event)?;
    let mut out = Vec::new();
    for row in rows {
        out.extend(row?);
    }
    Ok(out)
}

/// The newest event's position, and how far the harnesses were handed.
pub(crate) fn positions(conn: &Connection) -> Result<(i64, i64), StoreError> {
    Ok(conn.query_row(
        "SELECT (SELECT coalesce(max(seq), 0) FROM host_engagement_events),
                (SELECT seq FROM host_engagement_seen WHERE id = 1)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// A harness was handed the events through `seq`; never moves backwards.
pub(crate) fn seen(conn: &Connection, seq: i64) -> Result<(), StoreError> {
    conn.prepare_cached("UPDATE host_engagement_seen SET seq = ?1 WHERE id = 1 AND seq < ?1")?
        .execute([seq])?;
    Ok(())
}

/// The requests this host sent: id, title and when, oldest first.
pub(crate) fn asked(conn: &Connection) -> Result<Vec<(String, String, u64)>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT request_id, coalesce(json_extract(body, '$.title'), ''), at
         FROM engagement_requests ORDER BY at, request_id",
    )?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, read_uint(row, 2)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}
