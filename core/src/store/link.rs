//! A link approval keeps its exact sealed offer until the target joins.
//! The confirmed install records its registration purpose before any POST
//! (ARCHITECTURE.md D12; docs/guidelines/envelopes.md E2; keys.md K8).

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::StoreError;

pub(super) const MIGRATION: &str =
    "ALTER TABLE account ADD COLUMN registration TEXT NOT NULL DEFAULT 'account'
        CHECK (registration IN ('account', 'device'));
    ALTER TABLE account ADD COLUMN link_attempt_id TEXT;
    ALTER TABLE key_packages ADD COLUMN withdrawn INTEGER NOT NULL DEFAULT 0;
    CREATE TABLE link_approvals (
        window_id TEXT PRIMARY KEY,
        subject BLOB NOT NULL,
        offer_digest BLOB NOT NULL,
        device_name TEXT NOT NULL,
        approved_on TEXT NOT NULL,
        sealed BLOB NOT NULL,
        expires_at INTEGER NOT NULL,
        notice_id TEXT NOT NULL UNIQUE,
        offered INTEGER NOT NULL DEFAULT 0,
        received INTEGER NOT NULL DEFAULT 0,
        notified INTEGER NOT NULL DEFAULT 0,
        UNIQUE (subject, offer_digest)
    );";

pub(crate) struct Approval {
    pub window_id: String,
    pub subject: [u8; 32],
    pub offer_digest: [u8; 32],
    pub device_name: String,
    pub approved_on: String,
    pub sealed: Vec<u8>,
    pub expires_at: u64,
    pub notice_id: String,
    pub offered: bool,
    pub received: bool,
}

const APPROVAL: &str = "SELECT window_id, subject, device_name, approved_on, sealed, expires_at,
    notice_id, offered, offer_digest, received FROM link_approvals";

fn approval(row: &Row<'_>) -> rusqlite::Result<Approval> {
    Ok(Approval {
        window_id: row.get(0)?,
        subject: row.get(1)?,
        device_name: row.get(2)?,
        approved_on: row.get(3)?,
        sealed: row.get(4)?,
        expires_at: row.get::<_, i64>(5)? as u64,
        notice_id: row.get(6)?,
        offered: row.get(7)?,
        offer_digest: row.get(8)?,
        received: row.get(9)?,
    })
}

pub(crate) fn get(conn: &Connection, id: &str) -> Result<Option<Approval>, StoreError> {
    Ok(conn
        .prepare_cached(&format!("{APPROVAL} WHERE window_id = ?1"))?
        .query_row([id], approval)
        .optional()?)
}

pub(crate) fn prepare(conn: &Connection, journal: &Approval) -> Result<(), StoreError> {
    let expires_at = i64::try_from(journal.expires_at).map_err(|_| StoreError::Db)?;
    conn.execute(
        "INSERT INTO link_approvals (window_id, subject, device_name, approved_on, sealed,
             expires_at, notice_id, offer_digest) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            journal.window_id,
            journal.subject,
            journal.device_name,
            journal.approved_on,
            journal.sealed,
            expires_at,
            journal.notice_id,
            journal.offer_digest
        ],
    )?;
    Ok(())
}

/// A confirmed offer remains eligible until the exact subject registers,
/// even if the short-lived window can no longer deliver its reply.
pub(crate) fn pending(
    conn: &Connection,
    after: &str,
    limit: usize,
) -> Result<Vec<Approval>, StoreError> {
    let mut statement = conn.prepare_cached(&format!(
        "{APPROVAL} WHERE notified = 0 AND window_id > ?1 ORDER BY window_id LIMIT ?2"
    ))?;
    let rows = statement.query_map(params![after, limit as i64], approval)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn offered(conn: &Connection, window: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE link_approvals SET offered = 1, sealed = x'' WHERE window_id = ?1",
        [window],
    )?;
    Ok(())
}

pub(crate) fn discard(conn: &Connection, window: &str) -> Result<(), StoreError> {
    conn.execute(
        "DELETE FROM link_approvals WHERE window_id = ?1 AND NOT offered",
        [window],
    )?;
    Ok(())
}

/// Preserve the digest for receipts arriving after the window has ended.
pub(crate) fn window_ended(conn: &Connection, window: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE link_approvals SET sealed = x'' WHERE window_id = ?1",
        [window],
    )?;
    Ok(())
}

pub(crate) fn received(
    conn: &Connection,
    subject: &[u8; 32],
    digest: &[u8; 32],
) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE link_approvals SET offered = 1, received = 1, sealed = x''
         WHERE subject = ?1 AND offer_digest = ?2 AND NOT received",
        params![subject, digest],
    )? != 0)
}

/// Call in the transaction that queues the stable notice and stores the
/// name. A repeated upkeep pass must not produce a new notice or writer.
pub(crate) fn notify_once(
    conn: &Connection,
    window: &str,
    subject: &[u8; 32],
) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE link_approvals SET notified = 1
         WHERE window_id = ?1 AND subject = ?2 AND offered AND received AND NOT notified",
        params![window, subject],
    )? != 0)
}

pub(crate) fn bind_install(
    conn: &Connection,
    attempt_id: &str,
    own_group: &str,
    device_name: &str,
    approver_id: &str,
    approver_name: &str,
) -> Result<(), StoreError> {
    let installed = conn.execute(
        "UPDATE account SET registration = 'device', link_attempt_id = ?1, device_name = ?2
         WHERE id = 1 AND device_id IS NULL AND registration = 'account'",
        params![attempt_id, device_name],
    )?;
    if installed != 1 {
        return Err(StoreError::Db);
    }
    conn.execute(
        "INSERT INTO own_group (singleton, group_id) VALUES (1, ?1)",
        [own_group],
    )?;
    name_device(conn, approver_id, approver_name)
}

pub(crate) fn name_device(
    conn: &Connection,
    device_id: &str,
    name: &str,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO device_names (device_id, name) VALUES (?1, ?2)
         ON CONFLICT (device_id) DO UPDATE SET name = excluded.name",
        params![device_id, name],
    )?;
    Ok(())
}
