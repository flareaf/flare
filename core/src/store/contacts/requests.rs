//! Connection request restrictions and unverified labels (ARCHITECTURE.md
//! D4, D11; delivery.md D10). A label is not directory evidence.

use rusqlite::{Connection, OptionalExtension, params};

use crate::member_id;
use crate::outcome::BlockedEntry;
use crate::store::{StoreError, sql_uint};

pub(crate) const HINT_MIGRATION: &str = "ALTER TABLE contacts ADD COLUMN handle_hint TEXT;";

pub(crate) fn reject(conn: &Connection, peer: &[u8; 32]) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM contacts WHERE identity = ?1
         AND (blocked OR removed OR reach_suspended))",
        [peer],
        |row| row.get(0),
    )?)
}

pub(crate) fn stored_hint(
    conn: &Connection,
    peer: &[u8; 32],
) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT handle_hint FROM contacts WHERE identity = ?1 AND NOT removed",
            [peer],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

/// A Block can start with a stranger, before a reach slot or chat exists.
pub(crate) fn prepare_block(
    conn: &Connection,
    peer: &[u8; 32],
    handle: &str,
    at: u64,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO contacts (id, identity, created_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(identity) DO NOTHING",
        params![member_id(peer), peer, sql_uint(at)?],
    )?;
    hint(conn, peer, handle)?;
    Ok(())
}

pub(crate) fn hint(conn: &Connection, peer: &[u8; 32], handle: &str) -> Result<bool, StoreError> {
    if !crate::net::handles::valid_handle(handle) {
        return Ok(false);
    }
    // A delayed sibling can fill a blank label, but cannot overwrite a
    // verified binding or restore a handle displaced under a newer proof.
    Ok(conn.execute(
        "UPDATE contacts SET handle_hint = ?2
         WHERE identity = ?1 AND NOT removed AND handle_hint IS NULL
           AND handle IS NULL AND changed_index IS NULL",
        params![peer, handle],
    )? != 0)
}

pub(crate) fn blocked(conn: &Connection) -> Result<Vec<BlockedEntry>, StoreError> {
    let mut query = conn.prepare_cached(
        "SELECT id, name, coalesce(handle, handle_hint) FROM contacts
         WHERE blocked AND NOT removed ORDER BY name COLLATE NOCASE, id",
    )?;
    let rows = query.query_map([], |row| {
        Ok(BlockedEntry {
            id: row.get(0)?,
            name: row.get(1)?,
            handle: row.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}
