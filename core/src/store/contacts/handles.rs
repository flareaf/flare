//! Saved contact bindings and proof-only changes in SQLCipher (K5, K6, E2).

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::store::{StoreError, sql_uint};

mod sync;
pub(crate) use sync::{merge, projection};

const LOOKUP_INTERVAL: u64 = 24 * 60 * 60;
const SELECT: &str = "SELECT id, identity, handle, handle_slot, handle_index, handle_revision
    FROM contacts WHERE removed = 0 AND (name IS NOT NULL OR chat_id IS NOT NULL OR reach IS NOT NULL)";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Binding {
    pub slot: [u8; 32],
    pub index: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Snapshot {
    pub id: String,
    pub identity: [u8; 32],
    pub handle: Option<String>,
    pub binding: Option<Binding>,
    revision: i64,
}

pub(crate) enum Lookup {
    Same(Binding),
    Moved { key: [u8; 32], binding: Binding },
    Freed(Binding),
}

fn snapshot(row: &Row<'_>) -> rusqlite::Result<Snapshot> {
    let handle: Option<String> = row.get(2)?;
    let binding = match (handle.is_some(), row.get(3)?, row.get::<_, Option<i64>>(4)?) {
        (false, None, None) => None,
        (true, Some(slot), Some(index)) => Some(Binding {
            slot,
            index: u64::try_from(index)
                .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(4, index))?,
        }),
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok(Snapshot {
        id: row.get(0)?,
        identity: row.get(1)?,
        handle,
        binding,
        revision: row.get(5)?,
    })
}

pub(crate) fn for_handle(conn: &Connection, handle: &str) -> Result<Option<Snapshot>, StoreError> {
    Ok(conn
        .prepare_cached(&format!("{SELECT} AND handle = ?1"))?
        .query_row([handle], snapshot)
        .optional()?)
}

pub(crate) fn by_identity(
    conn: &Connection,
    identity: &[u8; 32],
) -> Result<Option<Snapshot>, StoreError> {
    Ok(conn
        .prepare_cached(&format!("{SELECT} AND identity = ?1"))?
        .query_row([identity], snapshot)
        .optional()?)
}

pub(crate) fn due_lookups(
    conn: &Connection,
    now: u64,
    limit: usize,
) -> Result<Vec<Snapshot>, StoreError> {
    let mut query = conn.prepare_cached(&format!(
        "{SELECT} AND handle IS NOT NULL AND (looked_up_at IS NULL OR looked_up_at <= ?1)
         ORDER BY looked_up_at, id LIMIT ?2"
    ))?;
    let since = now
        .checked_sub(LOOKUP_INTERVAL)
        .map(sql_uint)
        .transpose()?
        .unwrap_or(-1);
    let limit = i64::try_from(limit).map_err(|_| StoreError::Db)?;
    Ok(query
        .query_map(params![since, limit], snapshot)?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn watched_contacts(conn: &Connection) -> Result<Vec<Snapshot>, StoreError> {
    let mut query = conn.prepare_cached(&format!("{SELECT} AND handle IS NOT NULL ORDER BY id"))?;
    Ok(query
        .query_map([], snapshot)?
        .collect::<rusqlite::Result<_>>()?)
}

/// An unsigned absence may defer another request, but proves nothing about
/// the binding. This write cannot change a newer association or its proof.
pub(crate) fn defer_lookup(
    tx: &Transaction<'_>,
    prior: &Snapshot,
    at: u64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE contacts SET looked_up_at = max(coalesce(looked_up_at, 0), ?2)
         WHERE id = ?1 AND handle = ?3 AND handle_revision = ?4 AND identity = ?5 AND removed = 0",
        params![
            prior.id,
            sql_uint(at)?,
            prior.handle,
            prior.revision,
            prior.identity
        ],
    )?;
    Ok(())
}

/// `true` is an applied projection. The caller may commit a displaced old
/// association and install its proven successor in the same transaction.
pub(crate) fn set_lookup(
    tx: &Transaction<'_>,
    prior: &Snapshot,
    handle: &str,
    at: u64,
    evidence: Lookup,
) -> Result<bool, StoreError> {
    let at = sql_uint(at)?;
    let changed = match evidence {
        Lookup::Same(binding) => same(tx, prior, handle, at, binding)?,
        Lookup::Moved { key, binding }
            if key != prior.identity && after(prior, handle, binding) =>
        {
            tx.execute(
                "UPDATE contacts SET changed_key = ?5, changed_slot = ?6, changed_index = ?7,
                     moved_handle = handle, handle = NULL, handle_slot = NULL, handle_index = NULL,
                     handle_hint = NULL, changed_seen = 0,
                     handle_revision = handle_revision + 1, auto_verified_at = NULL,
                     looked_up_at = max(coalesce(looked_up_at, 0), ?8)
                 WHERE id = ?1 AND identity = ?2 AND handle_revision = ?3 AND handle = ?4
                   AND handle_slot = ?6 AND handle_index < ?7 AND removed = 0
                   AND (changed_index IS NULL OR changed_index < ?7)",
                params![
                    prior.id,
                    prior.identity,
                    prior.revision,
                    handle,
                    key,
                    binding.slot,
                    sql_uint(binding.index)?,
                    at
                ],
            )?
        }
        Lookup::Freed(binding) if after(prior, handle, binding) => tx.execute(
            "UPDATE contacts SET auto_verified_at = NULL, handle_index = ?5,
                 looked_up_at = max(coalesce(looked_up_at, 0), ?6)
             WHERE id = ?1 AND identity = ?2 AND handle_revision = ?3 AND handle = ?4
               AND handle_index < ?5 AND removed = 0",
            params![
                prior.id,
                prior.identity,
                prior.revision,
                handle,
                sql_uint(binding.index)?,
                at
            ],
        )?,
        Lookup::Moved { .. } | Lookup::Freed(_) => 0,
    };
    Ok(changed != 0)
}

fn after(prior: &Snapshot, handle: &str, binding: Binding) -> bool {
    prior.handle.as_deref() == Some(handle)
        && prior
            .binding
            .is_some_and(|old| old.slot == binding.slot && old.index < binding.index)
}

fn same(
    tx: &Transaction<'_>,
    prior: &Snapshot,
    handle: &str,
    at: i64,
    binding: Binding,
) -> Result<usize, StoreError> {
    if prior.handle.as_deref() == Some(handle) && prior.binding == Some(binding) {
        defer_lookup(tx, prior, u64::try_from(at).map_err(|_| StoreError::Db)?)?;
        return Ok(0);
    }
    Ok(tx.execute(
        "UPDATE contacts SET handle = ?5, handle_slot = ?6, handle_index = ?7,
             handle_revision = handle_revision + (handle IS NOT ?5),
             looked_up_at = max(coalesce(looked_up_at, 0), ?8),
             auto_verified_at = max(coalesce(auto_verified_at, 0), ?8)
         WHERE id = ?1 AND identity = ?2 AND handle_revision = ?3 AND handle IS ?4 AND removed = 0
           AND (moved_handle IS NOT ?5 OR changed_key IS NULL)
           AND (handle_index IS NULL OR handle_index < ?7)
           AND (changed_index IS NULL OR changed_index < ?7)
           AND (handle IS NOT ?5 OR handle_slot = ?6)
           AND NOT EXISTS (SELECT 1 FROM contacts AS other
                           WHERE other.id <> ?1 AND other.handle = ?5 AND other.removed = 0)",
        params![
            prior.id,
            prior.identity,
            prior.revision,
            prior.handle,
            handle,
            binding.slot,
            sql_uint(binding.index)?,
            at
        ],
    )?)
}

pub(crate) fn clear_changed(conn: &Connection, id: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE contacts SET changed_key = NULL,
             moved_handle = NULL, changed_seen = 0, handle_revision = handle_revision + 1
         WHERE id = ?1 AND changed_key IS NOT NULL",
        [id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests;
