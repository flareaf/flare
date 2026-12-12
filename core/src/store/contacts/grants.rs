//! Contact-grant authority cache, F1 selectors and pending writes in SQLCipher
//! (docs/guidelines/envelopes.md E2; docs/guidelines/keys.md K3).

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::codec::{b64url, sha256};
use crate::store::StoreError;

/// A saved grant and whether its signed reach check is still settling.
pub(crate) fn saved_grant(
    conn: &Connection,
    identity: &[u8; 32],
) -> Result<Option<(String, bool)>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT reach, reach_suspended FROM contacts
             WHERE identity = ?1 AND NOT blocked AND NOT removed AND reach IS NOT NULL",
        )?
        .query_row([identity], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?)
}

pub(crate) struct ReachRow {
    pub id: String,
    pub identity: [u8; 32],
    pub generation: u64,
    /// The signed restriction's version, which can predate the high-water.
    pub restriction_generation: u64,
    pub previous: Option<String>,
    pub previous_hash: Option<String>,
    pub pending: Option<String>,
    pub blocked: bool,
    pub removed: bool,
    pub active: bool,
    pub dirty: i64,
    pub cap_limited: bool,
    pub removal_hint: Option<u64>,
}

const REACH_ROWS: &str = "SELECT k.id, k.identity, k.mine_generation, k.mine_selector,
    k.reach_pending, k.blocked, k.removed, coalesce(c.state = 'active', 0), k.reach_dirty,
    k.mine_secret, k.cap_limited, k.removal_hint, k.restriction_generation
    FROM contacts k LEFT JOIN chats c ON c.id = k.chat_id";

fn reach_row(row: &Row<'_>) -> rusqlite::Result<ReachRow> {
    let generation: i64 = row.get(2)?;
    let restriction_generation: i64 = row.get(12)?;
    // The old selector and its secret remain the F1 journal until the cell
    // confirms retirement; only the commitment leaves this store.
    let previous_hash = match row.get_ref(9)? {
        ValueRef::Text(secret) => Some(b64url(&sha256(secret))),
        ValueRef::Null => None,
        value => {
            return Err(rusqlite::Error::InvalidColumnType(
                9,
                "mine_secret".into(),
                value.data_type(),
            ));
        }
    };
    Ok(ReachRow {
        id: row.get(0)?,
        identity: row.get(1)?,
        generation: u64::try_from(generation)
            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(2, generation))?,
        restriction_generation: u64::try_from(restriction_generation)
            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(12, restriction_generation))?,
        previous: row.get(3)?,
        previous_hash,
        pending: row.get(4)?,
        blocked: row.get(5)?,
        removed: row.get(6)?,
        active: row.get(7)?,
        dirty: row.get(8)?,
        cap_limited: row.get(10)?,
        removal_hint: row.get::<_, Option<i64>>(11)?.map(|hint| hint as u64),
    })
}

pub(crate) fn reach_by_id(conn: &Connection, id: &str) -> Result<Option<ReachRow>, StoreError> {
    Ok(conn
        .prepare_cached(&format!("{REACH_ROWS} WHERE k.id = ?1"))?
        .query_row([id], reach_row)
        .optional()?)
}

const UNBOUND: &str = "(k.mine_selector IS NOT NULL OR (k.mine_generation = 0 AND
    (k.blocked = 1 OR k.removed = 1 OR k.reach_pending IS NOT NULL)))";

pub(crate) fn reach_due(
    conn: &Connection,
    sweeping: bool,
    after: &str,
) -> Result<Vec<ReachRow>, StoreError> {
    let mut statement = conn.prepare_cached(&format!(
        "{REACH_ROWS}
         WHERE k.reach_pending IS NOT NULL OR k.reach_dirty != 0 OR {UNBOUND}
            OR (?1 AND k.id > ?2)
            OR (k.removed = 0 AND k.blocked = 0 AND k.reach_sent = 0 AND c.state = 'active'
                AND (k.cap_limited = 0 OR k.mine_generation != 0))
         ORDER BY k.id",
    ))?;
    let rows = statement.query_map(params![sweeping, after], reach_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn has_unbound(conn: &Connection) -> Result<bool, StoreError> {
    let sql = format!("SELECT EXISTS (SELECT 1 FROM contacts k WHERE {UNBOUND})");
    Ok(conn.query_row(&sql, [], |row| row.get(0))?)
}

pub(crate) fn pending(conn: &Connection, id: &str, json: Option<&str>) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE contacts SET reach_pending = ?2 WHERE id = ?1 AND reach_pending IS NOT ?2",
        params![id, json],
    )?;
    Ok(())
}

/// Capacity is a lifetime refusal to allocate this slot, not a decision
/// about its grant. Leave the F1 selector, restriction and dirty check intact.
pub(crate) fn mark_reach_capacity(conn: &Connection, id: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE contacts SET cap_limited = 1, reach_pending = NULL
         WHERE id = ?1 AND (cap_limited = 0 OR reach_pending IS NOT NULL)",
        [id],
    )?;
    Ok(())
}

/// A newer observation says nothing about an F1 token. Drop its local
/// journal only after the cell confirms the retirement itself.
pub(crate) fn retire_legacy(conn: &Connection, id: &str, previous: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE contacts SET mine_selector = NULL, mine_secret = NULL, mine_registered = 0
         WHERE id = ?1 AND mine_selector = ?2",
        params![id, previous],
    )?;
    Ok(())
}

/// Signed observations advance the projection, except that removal may
/// refine a block at the same revoked generation. A confirmed corrective
/// revoke below the high-water may restrict a permissive row, never relax or
/// replace a newer restriction. Remember its actual version for own baselines.
pub(crate) fn observe_grant(
    conn: &Connection,
    id: &str,
    generation: u64,
    blocked: bool,
    removed: bool,
    settled: bool,
) -> Result<(), StoreError> {
    let generation = i64::try_from(generation).map_err(|_| StoreError::Db)?;
    let changed = conn.execute(
        "UPDATE contacts SET
           reach_sent = 0, mine_generation = max(mine_generation, ?2),
           blocked = ?3, removed = ?4,
           restriction_generation = CASE WHEN ?3 OR ?4 THEN ?2 ELSE 0 END,
           reach = CASE WHEN ?4 THEN NULL ELSE reach END,
           handle_revision = handle_revision + (?4 AND NOT removed),
           handle = CASE WHEN ?4 THEN NULL ELSE handle END,
           handle_hint = CASE WHEN ?4 THEN NULL ELSE handle_hint END,
           handle_slot = CASE WHEN ?4 THEN NULL ELSE handle_slot END,
           handle_index = CASE WHEN ?4 THEN NULL ELSE handle_index END,
           auto_verified_at = CASE WHEN ?4 THEN NULL ELSE auto_verified_at END,
           looked_up_at = CASE WHEN ?4 THEN NULL ELSE looked_up_at END
         WHERE id = ?1 AND (
            mine_generation < ?2
            OR (mine_generation = ?2 AND (
                (?4 AND NOT removed) OR (?3 AND NOT blocked AND NOT removed)
                OR (restriction_generation < ?2 AND (blocked OR removed))
            ))
            OR (mine_generation > ?2 AND ?5 AND (?3 OR ?4) AND NOT blocked AND NOT removed)
         )",
        params![id, generation, blocked, removed, settled],
    )?;
    if changed != 0 && (blocked || removed) {
        conn.execute(
            "DELETE FROM history_contact_reach WHERE contact_id = ?1",
            [id],
        )?;
    }
    if settled {
        pending(conn, id, None)?;
    }
    Ok(())
}

pub(crate) fn unsent_chat(conn: &Connection, id: &str) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT k.chat_id FROM contacts k JOIN chats c ON c.id = k.chat_id
             WHERE k.id = ?1 AND k.removed = 0 AND k.blocked = 0 AND k.reach_sent = 0
               AND c.state = 'active'",
            [id],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn set_reach_sent(conn: &Connection, id: &str) -> Result<(), StoreError> {
    conn.execute("UPDATE contacts SET reach_sent = 1 WHERE id = ?1", [id])?;
    Ok(())
}
