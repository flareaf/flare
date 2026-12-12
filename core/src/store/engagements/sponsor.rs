//! Whether a joined room's sponsor checked against the key log, kept so the
//! room shows its sponsor verified without making them a contact
//! (docs/guidelines/agents.md A8; docs/guidelines/envelopes.md E8;
//! docs/guidelines/keys.md K6).

use rusqlite::{Connection, OptionalExtension, params};

use super::super::StoreError;

pub(in crate::store) const MIGRATION: &str = "ALTER TABLE engagements ADD COLUMN
    sponsor_verified INTEGER NOT NULL DEFAULT 0 CHECK (sponsor_verified IN (0, 1));";

/// The key log proved the sponsor of the room `mls_id`; `false` when this
/// device holds no such room or it was proved already.
pub(crate) fn sponsor_proved(conn: &Connection, mls_id: &[u8]) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "UPDATE engagements SET sponsor_verified = 1
             WHERE mls_id = ?1 AND sponsor_verified = 0",
        )?
        .execute(params![mls_id])?
        != 0)
}

/// Whether the key log proved the sponsor of the room `mls_id`.
pub(crate) fn sponsor_verified(conn: &Connection, mls_id: &[u8]) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached("SELECT sponsor_verified FROM engagements WHERE mls_id = ?1")?
        .query_row(params![mls_id], |row| row.get(0))
        .optional()?
        .unwrap_or(false))
}
