//! Groups nobody is left in (docs/guidelines/delivery.md D20): a group none
//! of whose member rows has been a live device since a cutoff is deleted,
//! with its member rows and the answers kept for its retries; each cell
//! that holds members of it is told they left, so it forgets the group.
//! Found on a reader, then each one checked again and deleted in a write of
//! its own, so no other write waits for the whole scan.

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::api::delivery::cells::NoticeKind;
use crate::store::StoreResult;
use crate::store::outbox::{Room, by_host, notice_tx};

/// Whether the group has had no live member since `?1`: a member on another
/// cell (no mailbox here) counts until its cell reported it left, and a
/// device until it was removed or its credential ended.
const NO_LIVE_MEMBER: &str = "NOT EXISTS (SELECT 1 FROM group_members m \
    LEFT JOIN mailboxes x ON x.mailbox_id = m.mailbox_id \
    LEFT JOIN devices d ON d.device_id = x.device_id \
    WHERE m.group_id = g.group_id AND ((m.mailbox_id IS NULL \
    AND (m.left_at IS NULL OR m.left_at > ?1)) \
    OR (m.mailbox_id IS NOT NULL \
    AND (d.removed_at IS NULL OR d.removed_at > ?1) \
    AND (d.not_after IS NULL OR d.not_after > ?1))))";

/// The groups with no live member since `since`.
pub(super) fn ended(conn: &Connection, since: i64) -> StoreResult<Vec<String>> {
    let sql = format!("SELECT g.group_id FROM groups g WHERE {NO_LIVE_MEMBER}");
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map([since], |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Deletes `group_id` if it still has had no live member since `since`,
/// with its members and the answers kept under each of `scopes` followed by
/// its id, and queues at `now` a `left` for its members on each peer.
/// Whether it went.
pub(super) fn delete_tx(
    tx: &Transaction<'_>,
    room: &Room,
    group_id: &str,
    (since, now): (i64, i64),
    scopes: &[&str],
) -> StoreResult<bool> {
    let sql = format!("SELECT {NO_LIVE_MEMBER} FROM groups g WHERE g.group_id = ?2");
    let still: Option<bool> = tx
        .query_row(&sql, params![since, group_id], |row| row.get(0))
        .optional()?;
    if still != Some(true) {
        return Ok(false);
    }
    let remote: Vec<(String, String)> = {
        let sql = "SELECT member_ref, cell_host FROM group_members \
                   WHERE group_id = ?1 AND cell_host IS NOT NULL ORDER BY member_ref";
        let mut statement = tx.prepare(sql)?;
        let rows = statement.query_map([group_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (host, refs) in by_host(remote) {
        notice_tx(tx, room, (&host, group_id), NoticeKind::Left, refs, now)?;
    }
    tx.execute("DELETE FROM group_members WHERE group_id = ?1", [group_id])?;
    for scope in scopes {
        let sql = "DELETE FROM idempotency WHERE scope = ?1";
        tx.execute(sql, [format!("{scope}{group_id}")])?;
    }
    tx.execute("DELETE FROM groups WHERE group_id = ?1", [group_id])?;
    Ok(true)
}
