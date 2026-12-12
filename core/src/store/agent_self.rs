//! One persisted host identity and its sponsor-issued credential (ARCHITECTURE.md
//! §6; docs/guidelines/envelopes.md E2, E4; docs/guidelines/agents.md A5).

use rusqlite::{Connection, OptionalExtension, params};

use super::{StoreError, sql_uint};

pub(super) const MIGRATION: &str = "CREATE TABLE agent_self (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    agent_id TEXT NOT NULL,
    sponsor BLOB NOT NULL CHECK (length(sponsor) = 32),
    envelope BLOB NOT NULL CHECK (length(envelope) = 142),
    card BLOB NOT NULL,
    expires_at INTEGER NOT NULL CHECK (expires_at > 0)
) STRICT;";

pub(super) const TRANSPORT_MIGRATION: &str =
    "ALTER TABLE agent_self ADD COLUMN ended TEXT CHECK (ended = 'revoked');";

pub(crate) struct Host {
    pub id: String,
    pub sponsor: [u8; 32],
    pub envelope: Vec<u8>,
    pub card: Vec<u8>,
    pub expires_at: u64,
    pub revoked: bool,
}

pub(crate) fn insert(
    conn: &Connection,
    id: &str,
    sponsor: &[u8; 32],
    envelope: &[u8],
    card: &[u8],
    expires_at: u64,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO agent_self (singleton, agent_id, sponsor, envelope, card, expires_at)
         VALUES (1, ?1, ?2, ?3, ?4, ?5)",
        params![
            id,
            sponsor.as_slice(),
            envelope,
            card,
            sql_uint(expires_at)?
        ],
    )?;
    Ok(())
}

pub(crate) fn get(conn: &Connection) -> Result<Option<Host>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT agent_id, sponsor, envelope, card, expires_at, ended IS NOT NULL
         FROM agent_self WHERE singleton = 1",
        )?
        .query_row([], |row| {
            Ok(Host {
                id: row.get(0)?,
                sponsor: row.get(1)?,
                envelope: row.get(2)?,
                card: row.get(3)?,
                expires_at: row.get::<_, i64>(4)? as u64,
                revoked: row.get(5)?,
            })
        })
        .optional()?)
}

pub(crate) fn renew(
    conn: &Connection,
    id: &str,
    envelope: &[u8],
    card: &[u8],
    expires_at: u64,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "UPDATE agent_self SET envelope = ?2, card = ?3, expires_at = ?4
         WHERE singleton = 1 AND agent_id = ?1 AND expires_at < ?4",
        )?
        .execute(params![id, envelope, card, sql_uint(expires_at)?])?
        == 1)
}

pub(crate) fn mark_revoked(conn: &Connection, id: &str) -> Result<bool, StoreError> {
    Ok(conn.prepare_cached(
        "UPDATE agent_self SET ended = 'revoked' WHERE singleton = 1 AND agent_id = ?1 AND ended IS NULL",
    )?.execute([id])? == 1)
}
