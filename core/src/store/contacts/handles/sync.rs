//! A sibling may share its verified contact projection only through the
//! own group. Use the log index to reject an older seed (K6, D12).

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::content::{ContactHandleFrame, ContactHandleProof, ContactHandleStatus};
use crate::net::handles::valid_handle;
use crate::store::read_uint;

use super::{Binding, Lookup, StoreError, by_identity, set_lookup, sql_uint};

pub(crate) fn projection(
    conn: &Connection,
    identity: [u8; 32],
) -> Result<Option<ContactHandleFrame>, StoreError> {
    Ok(conn.prepare_cached(
        "SELECT coalesce(moved_handle, handle), CASE WHEN moved_handle IS NOT NULL THEN changed_slot ELSE handle_slot END,
                CASE WHEN moved_handle IS NOT NULL THEN changed_index ELSE handle_index END,
                looked_up_at, changed_key, auto_verified_at IS NOT NULL
         FROM contacts WHERE identity = ?1 AND removed = 0 AND coalesce(moved_handle, handle) IS NOT NULL",
    )?.query_row([identity], |row| {
        let key = row.get::<_, Option<[u8; 32]>>(4)?;
        let status = if let Some(key) = key { ContactHandleStatus::Moved { key } }
            else if row.get::<_, bool>(5)? { ContactHandleStatus::Same } else { ContactHandleStatus::Freed };
        Ok(ContactHandleFrame { identity, proof: ContactHandleProof {
            handle: row.get(0)?, slot: row.get(1)?, index: read_uint(row, 2)?, at: read_uint(row, 3)?, status,
        } })
    }).optional()?)
}

/// `(changed, moved)`: only an applied binding change emits the typed event.
pub(crate) fn merge(
    tx: &Transaction<'_>,
    frame: &ContactHandleFrame,
) -> Result<(bool, bool), StoreError> {
    let ContactHandleProof {
        handle,
        slot,
        index,
        at,
        status,
    } = &frame.proof;
    if !valid_handle(handle)
        || *index == 0
        || *at == 0
        || sql_uint(*index).is_err()
        || sql_uint(*at).is_err()
    {
        return Ok((false, false));
    }
    let Some(prior) = by_identity(tx, &frame.identity)? else {
        return Ok((false, false));
    };
    let binding = Binding {
        slot: *slot,
        index: *index,
    };
    let changed =
        match *status {
            ContactHandleStatus::Same => {
                set_lookup(tx, &prior, handle, *at, Lookup::Same(binding))?
            }
            ContactHandleStatus::Freed => {
                if prior.handle.is_some() {
                    set_lookup(tx, &prior, handle, *at, Lookup::Freed(binding))?
                } else {
                    tx.execute(
                        "UPDATE contacts SET handle = ?2, handle_slot = ?3, handle_index = ?4,
                         handle_revision = handle_revision + 1, looked_up_at = ?5
                     WHERE id = ?1 AND handle IS NULL AND changed_key IS NULL AND NOT removed
                       AND (changed_index IS NULL OR changed_index < ?4)
                       AND NOT EXISTS (SELECT 1 FROM contacts WHERE handle = ?2)",
                        params![prior.id, handle, slot, sql_uint(*index)?, sql_uint(*at)?],
                    )? != 0
                }
            }
            ContactHandleStatus::Moved { key } if key == frame.identity => false,
            ContactHandleStatus::Moved { key } => {
                if prior.handle.is_some() {
                    set_lookup(tx, &prior, handle, *at, Lookup::Moved { key, binding })?
                } else {
                    tx.execute(
                    "UPDATE contacts SET changed_key = ?2, changed_slot = ?3, changed_index = ?4,
                         moved_handle = ?5, handle_hint = NULL, changed_seen = 0,
                         handle_revision = handle_revision + 1, looked_up_at = ?6
                     WHERE id = ?1 AND handle IS NULL AND NOT removed
                       AND (changed_index IS NULL OR (changed_slot = ?3 AND changed_index < ?4))",
                    params![prior.id, key, slot, sql_uint(*index)?, handle, sql_uint(*at)?],
                )? != 0
                }
            }
        };
    Ok((
        changed,
        changed && matches!(status, ContactHandleStatus::Moved { .. }),
    ))
}
