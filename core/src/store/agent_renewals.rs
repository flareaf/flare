//! A sponsor's explicit renewal intent, durable before any cell write
//! (docs/guidelines/agents.md A3; docs/guidelines/envelopes.md E2).

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::{StoreError, sql_uint};

pub(super) const MIGRATION: &str = "CREATE TABLE agent_renewals (
    agent_id TEXT NOT NULL PRIMARY KEY REFERENCES agents(id) ON DELETE CASCADE,
    agent_key BLOB NOT NULL CHECK (length(agent_key) = 32),
    envelope BLOB NOT NULL,
    card BLOB NOT NULL,
    expires_at INTEGER NOT NULL CHECK (expires_at > 0),
    not_before INTEGER NOT NULL DEFAULT 0
);";

pub(crate) struct PendingRenewal {
    pub agent_id: String,
    pub agent_key: [u8; 32],
    pub envelope: Vec<u8>,
    pub card: Vec<u8>,
    pub expires_at: u64,
}

pub(crate) fn begin(conn: &Connection, entry: &PendingRenewal) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "INSERT INTO agent_renewals (agent_id, agent_key, envelope, card, expires_at)
         SELECT id, ?2, ?3, ?4, ?5 FROM agents
         WHERE id = ?1 AND agent_key = ?2 AND state <> 'revoked' AND expires_at < ?5
         ON CONFLICT (agent_id) DO NOTHING",
        params![
            entry.agent_id,
            entry.agent_key.as_slice(),
            entry.envelope,
            entry.card,
            sql_uint(entry.expires_at)?
        ],
    )? != 0)
}

pub(crate) fn get(conn: &Connection, id: &str) -> Result<Option<PendingRenewal>, StoreError> {
    Ok(conn.query_row(
        "SELECT agent_id, agent_key, envelope, card, expires_at FROM agent_renewals WHERE agent_id = ?1",
        [id], row,
    ).optional()?)
}

pub(crate) fn next(conn: &Connection, now: u64) -> Result<Option<PendingRenewal>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT agent_id, agent_key, envelope, card, expires_at FROM agent_renewals
         WHERE not_before <= ?1 ORDER BY rowid LIMIT 1",
            [sql_uint(now)?],
            row,
        )
        .optional()?)
}

pub(crate) fn postpone(conn: &Connection, id: &str, until: u64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE agent_renewals SET not_before = ?2 WHERE agent_id = ?1",
        params![id, sql_uint(until)?],
    )?;
    Ok(())
}

pub(crate) fn clear(conn: &Connection, id: &str) -> Result<bool, StoreError> {
    Ok(conn.execute("DELETE FROM agent_renewals WHERE agent_id = ?1", [id])? != 0)
}

fn row(row: &Row<'_>) -> rusqlite::Result<PendingRenewal> {
    Ok(PendingRenewal {
        agent_id: row.get(0)?,
        agent_key: row.get(1)?,
        envelope: row.get(2)?,
        card: row.get(3)?,
        expires_at: row.get::<_, i64>(4)? as u64,
    })
}
