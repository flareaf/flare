//! What the outbox holds, in bytes, and its caps (docs/guidelines/cells.md C10; delivery.md D19).
//!
//! The outbox is capped as a mailbox is: each `(peer, group)` at a
//! mailbox's 64 MiB and each peer at `FLARE_OUTBOX_MAX_BYTES`. Past either,
//! the oldest rows that carry a message go; a commit, a welcome or a notice
//! never does, as a mailbox gives up messages before what a group needs.
//! `outbox_held` keeps the counts, so nothing sums the rows' bodies.

use std::collections::HashMap;

use rusqlite::{OptionalExtension, Params, Transaction, params};

use crate::store::StoreResult;
use crate::store::mailbox::MAX_HELD_BYTES;

/// Adds `delta` bytes, negative for a row that went, to what `host` holds
/// for `group` and to what it holds in all. A count that reaches 0 goes.
pub(super) fn held_add_tx(
    tx: &Transaction<'_>,
    host: &str,
    group: &str,
    delta: i64,
) -> StoreResult<()> {
    let sql = "INSERT INTO outbox_held (peer_host, group_id, bytes) VALUES (?1, ?2, ?3) \
               ON CONFLICT (peer_host, group_id) DO UPDATE SET bytes = bytes + excluded.bytes";
    for group in [group, ""] {
        tx.execute(sql, params![host, group, delta])?;
    }
    let sql = "DELETE FROM outbox_held WHERE peer_host = ?1 AND group_id IN (?2, '') \
               AND bytes <= 0";
    tx.execute(sql, params![host, group])?;
    Ok(())
}

/// What `host` holds for `group`, or in all for `""`.
fn held_tx(tx: &Transaction<'_>, host: &str, group: &str) -> StoreResult<i64> {
    let sql = "SELECT bytes FROM outbox_held WHERE peer_host = ?1 AND group_id = ?2";
    let held = tx.query_row(sql, [host, group], |row| row.get(0));
    Ok(held.optional()?.unwrap_or(0))
}

/// Deletes the outbox rows `condition` selects and takes their bytes off
/// what is held. Returns how many went.
pub(super) fn delete_rows_tx(
    tx: &Transaction<'_>,
    condition: &str,
    values: impl Params,
) -> StoreResult<u64> {
    let sql =
        format!("DELETE FROM outbox WHERE {condition} RETURNING peer_host, group_id, length(body)");
    let mut statement = tx.prepare(&sql)?;
    let rows = statement.query_map(values, |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    let mut gone: HashMap<(String, String), i64> = HashMap::new();
    let mut count = 0;
    for row in rows {
        let (host, group, size) = row?;
        *gone.entry((host, group)).or_default() += size;
        count += 1;
    }
    for ((host, group), size) in gone {
        held_add_tx(tx, &host, &group, -size)?;
    }
    Ok(count)
}

/// Drops the oldest message rows of `host`'s `group` while the group holds
/// more than a mailbox may, then of all of `host`'s groups while the peer
/// holds more than `peer_max`. Returns how many went.
pub(super) fn make_room_tx(
    tx: &Transaction<'_>,
    host: &str,
    group: &str,
    peer_max: i64,
) -> StoreResult<u64> {
    let mut dropped = 0;
    let in_group = "id = (SELECT id FROM outbox WHERE peer_host = ?1 AND group_id = ?2 \
                    AND message = 1 ORDER BY id LIMIT 1)";
    while held_tx(tx, host, group)? > MAX_HELD_BYTES {
        match delete_rows_tx(tx, in_group, params![host, group])? {
            0 => break,
            gone => dropped += gone,
        }
    }
    // `+peer_host` keeps the index out: the rows are walked in id order to
    // the first one, rather than all of the peer's sorted.
    let in_peer = "id = (SELECT id FROM outbox WHERE +peer_host = ?1 AND message = 1 \
                   ORDER BY id LIMIT 1)";
    while held_tx(tx, host, "")? > peer_max {
        match delete_rows_tx(tx, in_peer, [host])? {
            0 => break,
            gone => dropped += gone,
        }
    }
    Ok(dropped)
}
