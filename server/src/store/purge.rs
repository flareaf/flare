//! Deleting an account (docs/guidelines/keys.md K2, K5, K7;
//! docs/guidelines/agents.md A4; docs/guidelines/release.md R5): when the
//! removal of a device or an agent leaves an account with no live device,
//! the same transaction deletes the account and every row it has. A
//! person's device that is not removed is live, and so is an agent that is
//! neither revoked nor ended; an ended agent is revoked here first, as its
//! sponsor would. Of its keys only their SHA-256 is kept, in
//! `key_tombstones`, one row each, with no time and no link, and a
//! registration of a tombstoned key is refused as a removed key is. Its
//! key-log leaves keep their hashes, so the log still verifies, and lose
//! the key and the opening that tied them to it: a proof for the key, or
//! for a handle it held, then answers as not found. Its handle is freed
//! and held for nobody for 30 days.
//!
//! Cells: the account's own cell purges it. A group homed elsewhere that
//! one of its devices was handed into was told it left when the device was
//! removed (`notify_homes_tx`). What stays on another cell is the
//! directory's: for an account homed on a cell that is not the directory,
//! the directory keeps its `homes` row, its key-log leaves with the key and
//! their openings, and its handle if the account did not free it first,
//! until the directory is told; no notice between cells says so yet.

use rusqlite::{Connection, Transaction, params};

use super::accounts::remove_device_tx;
use super::handles::{free_tx, held_tx};
use super::outbox::{Room, notify_homes_tx};
use super::{StoreResult, invalid};
use crate::address::DeviceId;
use crate::api::delivery::cells::NoticeKind;
use crate::auth::tokens::sha256;

/// Whether `key`'s SHA-256 is tombstoned: an identity key or a device's or
/// an agent's key of an account that was purged.
pub(crate) fn tombstoned(conn: &Connection, key: &[u8; 32]) -> rusqlite::Result<bool> {
    let sql = "SELECT EXISTS (SELECT 1 FROM key_tombstones WHERE key_hash = ?1)";
    conn.query_row(sql, [sha256(key)], |row| row.get(0))
}

/// The id a new mailbox takes: above every mailbox there is and every one a
/// purge deleted, so no id is given out twice.
pub(crate) const NEXT_MAILBOX: &str = "MAX(COALESCE((SELECT MAX(mailbox_id) FROM mailboxes), 0), \
     COALESCE((SELECT high FROM mailbox_high WHERE id = 1), 0)) + 1";

/// Whether the account has a person's device that is not removed, or an
/// agent that is neither revoked (its device is removed with it) nor ended
/// at `?2` (its device's `not_after` moves with its expiry).
const LIVE: &str = "SELECT EXISTS (SELECT 1 FROM devices d \
     WHERE d.identity_key = ?1 AND d.removed_at IS NULL \
     AND (d.kind = 'device' OR d.not_after > ?2))";

/// The mailboxes of the account's devices and agents.
const MAILBOXES: &str = "SELECT m.mailbox_id FROM mailboxes m \
     JOIN devices d ON d.device_id = m.device_id WHERE d.identity_key = ?1";

/// The account's devices and agents.
const DEVICES: &str = "SELECT device_id FROM devices WHERE identity_key = ?1";

fn column<T: rusqlite::types::FromSql>(
    tx: &Transaction<'_>,
    sql: &str,
    identity_key: &[u8; 32],
) -> rusqlite::Result<Vec<T>> {
    let mut statement = tx.prepare(sql)?;
    let rows = statement.query_map([identity_key], |row| row.get(0))?;
    rows.collect()
}

/// Purges the account with this identity key when it has no live device
/// left at `now`, and says whether it did. An account that is not on this
/// cell is left alone.
pub(crate) fn purge_if_gone_tx(
    tx: &Transaction<'_>,
    room: &Room,
    identity_key: &[u8; 32],
    now: i64,
) -> StoreResult<bool> {
    let sql = "SELECT EXISTS (SELECT 1 FROM accounts WHERE identity_key = ?1)";
    let exists: bool = tx.query_row(sql, [identity_key], |row| row.get(0))?;
    if !exists || tx.query_row(LIVE, params![identity_key, now], |row| row.get(0))? {
        return Ok(false);
    }
    // Agents that ended without a revocation: revoked as the sponsor would
    // (A4), so each group's home stops its commits until one removes it.
    let sql = "SELECT device_id FROM devices WHERE identity_key = ?1 AND removed_at IS NULL";
    for id in column::<String>(tx, sql, identity_key)? {
        let sql = "UPDATE agents SET revoked_at = COALESCE(revoked_at, ?2) WHERE agent_id = ?1";
        tx.execute(sql, params![id, now])?;
        notify_homes_tx(tx, room, &id, NoticeKind::AgentRevoked, now)?;
        let device_id: DeviceId = id.parse().map_err(|_| invalid())?;
        remove_device_tx(tx, room, &device_id, now)?;
    }
    purge_tx(tx, identity_key, now)?;
    Ok(true)
}

/// Deletes the account and its rows. Its devices are all removed.
fn purge_tx(tx: &Transaction<'_>, identity_key: &[u8; 32], now: i64) -> StoreResult<()> {
    // The tombstone needs the binding's opening, so the handle is freed
    // before the leaves forget it (K7), and held for nobody.
    if let Some((handle, slot)) = held_tx(tx, identity_key)? {
        free_tx(tx, (&handle, slot), identity_key, None, now)?;
    }
    let sql = "UPDATE handles_freed SET identity_key = NULL WHERE identity_key = ?1";
    tx.execute(sql, [identity_key])?;
    let mut keys = column::<[u8; 32]>(
        tx,
        "SELECT subject_key FROM devices WHERE identity_key = ?1",
        identity_key,
    )?;
    keys.push(*identity_key);
    for key in &keys {
        let sql = "INSERT OR IGNORE INTO key_tombstones (key_hash) VALUES (?1)";
        tx.execute(sql, [sha256(key)])?;
    }
    // Hashes stay: every head and proof already given still verifies (K5).
    let sql = "UPDATE log_leaves SET identity_key = NULL, opening = NULL WHERE identity_key = ?1";
    tx.execute(sql, [identity_key])?;
    // A group keeps the member rows its commits name, with no mailbox and
    // marked left; an agent's stays revoked, so the group's next commit
    // must remove it (A4).
    let sql = format!(
        "UPDATE group_members SET left_at = COALESCE(left_at, ?2), \
         agent_revoked_at = CASE WHEN agent_id IS NULL THEN agent_revoked_at \
         ELSE COALESCE(agent_revoked_at, ?2) END, \
         mailbox_id = NULL, device_id = NULL, agent_id = NULL \
         WHERE mailbox_id IN ({MAILBOXES})"
    );
    tx.execute(&sql, params![identity_key, now])?;
    let sql = "INSERT INTO mailbox_high (id, high) SELECT 1, m.mailbox_id FROM mailboxes m \
               JOIN devices d ON d.device_id = m.device_id WHERE d.identity_key = ?1 \
               ORDER BY m.mailbox_id DESC LIMIT 1 \
               ON CONFLICT (id) DO UPDATE SET high = MAX(high, excluded.high)";
    tx.execute(sql, [identity_key])?;
    for table in ["handed_members", "mailbox_items"] {
        let sql = format!("DELETE FROM {table} WHERE mailbox_id IN ({MAILBOXES})");
        tx.execute(&sql, [identity_key])?;
    }
    let sql = format!(
        "DELETE FROM welcome_tickets WHERE ref IN \
         (SELECT ref FROM key_packages WHERE device_id IN ({DEVICES}))"
    );
    tx.execute(&sql, [identity_key])?;
    for table in ["key_packages", "push_targets", "blob_reads", "mailboxes"] {
        let sql = format!("DELETE FROM {table} WHERE device_id IN ({DEVICES})");
        tx.execute(&sql, [identity_key])?;
    }
    let sql =
        format!("DELETE FROM pairings WHERE agent_id IN ({DEVICES}) OR answered_by IN ({DEVICES})");
    tx.execute(&sql, [identity_key])?;
    tx.execute(
        "DELETE FROM agents WHERE sponsor_identity = ?1",
        [identity_key],
    )?;
    // A reach slot names its token, so the slots go before the tokens.
    for table in [
        "devices",
        "contact_reach",
        "contact_reach_usage",
        "contact_tokens",
        "homes",
        "accounts",
    ] {
        let sql = format!("DELETE FROM {table} WHERE identity_key = ?1");
        tx.execute(&sql, [identity_key])?;
    }
    Ok(())
}
