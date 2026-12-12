//! A group's members on this cell and on others (docs/guidelines/cells.md C9; delivery.md D15).
//!
//! A member on this cell is a reference and a mailbox; a member on another
//! cell is a reference and that cell's host, and what is queued for it
//! leaves through the outbox in the same transaction.

use rusqlite::{OptionalExtension, Transaction, params};

use crate::api::delivery::mailbox::ItemKind;
use crate::store::StoreResult;
use crate::store::enforcement::NOT_SUSPENDED;
use crate::store::mailbox::enqueue_tx;
use crate::store::outbox::{Room, by_host, hand_off_tx};

/// The mailboxes of a group's members on this cell, each once: a device
/// that was welcomed under two references still gets an item once. A
/// removed device gets nothing more, though its member rows stay until the
/// group's commits remove it, and nor does a suspended account's.
pub(crate) fn member_mailboxes_tx(tx: &Transaction<'_>, group_id: &str) -> StoreResult<Vec<i64>> {
    let sql = format!(
        "SELECT DISTINCT g.mailbox_id FROM group_members g \
         JOIN mailboxes m ON m.mailbox_id = g.mailbox_id \
         JOIN devices d ON d.device_id = m.device_id \
         WHERE g.group_id = ?1 AND d.removed_at IS NULL AND {NOT_SUSPENDED}"
    );
    let mut statement = tx.prepare(&sql)?;
    let rows = statement.query_map([group_id], |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The group's members on other cells, `(member_ref, cell_host)`, without
/// those whose cell reported them `left`.
pub(crate) fn member_cells_tx(
    tx: &Transaction<'_>,
    group_id: &str,
) -> StoreResult<Vec<(String, String)>> {
    let sql = "SELECT member_ref, cell_host FROM group_members \
               WHERE group_id = ?1 AND cell_host IS NOT NULL AND left_at IS NULL \
               ORDER BY member_ref";
    let mut statement = tx.prepare(sql)?;
    let rows = statement.query_map([group_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Whether `member_ref` is a member of the group already.
pub(crate) fn member_exists_tx(
    tx: &Transaction<'_>,
    group_id: &str,
    member_ref: &str,
) -> StoreResult<bool> {
    let sql = "SELECT EXISTS (SELECT 1 FROM group_members \
               WHERE group_id = ?1 AND member_ref = ?2)";
    Ok(tx.query_row(sql, [group_id, member_ref], |row| row.get(0))?)
}

/// Where a welcome for this reference goes: the mailbox of the device the
/// key package was published by, that device's id, and whether it is an
/// agent. The row is read and never its bytes: a claimed package has none.
/// `None` when the reference has no row, was never handed out, or its
/// device was removed.
pub(crate) fn resolve_ref_tx(
    tx: &Transaction<'_>,
    reference: &str,
) -> StoreResult<Option<(i64, String, bool)>> {
    let sql = "SELECT m.mailbox_id, d.device_id, d.kind = 'agent' FROM key_packages k \
               JOIN devices d ON d.device_id = k.device_id \
               JOIN mailboxes m ON m.device_id = k.device_id \
               WHERE k.ref = ?1 AND (k.claimed_at IS NOT NULL OR k.last_resort = 1) \
               AND d.removed_at IS NULL";
    let row = tx.query_row(sql, [reference], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    });
    Ok(row.optional()?)
}

/// A member row: a mailbox on this cell, or the host of the cell it is on.
pub(crate) fn insert_member_tx(
    tx: &Transaction<'_>,
    group_id: &str,
    member_ref: &str,
    mailbox_id: Option<i64>,
    agent_id: Option<&str>,
    cell_host: Option<&str>,
) -> StoreResult<()> {
    let sql = "INSERT INTO group_members (group_id, member_ref, mailbox_id, agent_id, cell_host) \
               VALUES (?1, ?2, ?3, ?4, ?5)";
    tx.execute(
        sql,
        params![group_id, member_ref, mailbox_id, agent_id, cell_host],
    )?;
    Ok(())
}

/// Queues `bytes` once in the mailbox of every member on this cell and puts
/// what is for members on other cells into the outbox, inside the caller's
/// transaction (C9), for the peers `room` allows. Returns the local
/// mailboxes to notify after commit.
pub(crate) fn deliver_tx(
    tx: &Transaction<'_>,
    room: &mut Room,
    group: &str,
    kind: ItemKind,
    bytes: &[u8],
    now: i64,
) -> StoreResult<Vec<i64>> {
    let local = member_mailboxes_tx(tx, group)?;
    for id in &local {
        enqueue_tx(tx, *id, kind, Some(group), bytes, now)?;
    }
    for (host, refs) in by_host(member_cells_tx(tx, group)?) {
        hand_off_tx(tx, room, (&host, group), &refs, (kind, bytes), now)?;
    }
    Ok(local)
}
