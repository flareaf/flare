//! Accounts, devices and their mailboxes (docs/guidelines/keys.md K2;
//! ARCHITECTURE.md D3, D5): an account is an identity key, a device is a
//! key it signed, and a device and its mailbox are made in one transaction.
//! A removed device keeps its row, so its key is never registered again;
//! when the account has no live device left, it is purged in the same
//! transaction and its keys are tombstoned (`store::purge`).

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, Params, Row, Transaction, params};

use super::homes::{HomeInsert, home_insert_tx};
use super::keylog::log_append_tx;
use super::keys::{KeyPackage, insert_packages_tx};
use super::outbox::{Room, notify_homes_tx, release_device_tx};
use super::purge::{NEXT_MAILBOX, purge_if_gone_tx, tombstoned};
use super::{SqliteStore, StoreError, StoreResult};
use crate::address::DeviceId;
use crate::api::delivery::cells::NoticeKind;
use crate::keylog::leaf::Leaf;

/// What a row of `devices` is: a person's device, or an agent an account
/// sponsors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    Device,
    Agent,
}

impl DeviceKind {
    /// The text the `kind` column holds.
    pub fn as_str(self) -> &'static str {
        match self {
            DeviceKind::Device => "device",
            DeviceKind::Agent => "agent",
        }
    }

    fn parse(text: &str) -> Option<DeviceKind> {
        match text {
            "device" => Some(DeviceKind::Device),
            "agent" => Some(DeviceKind::Agent),
            _ => None,
        }
    }
}

/// A device to register. Its credential has been verified (K2) by the
/// caller: the store checks no signature.
pub struct NewDeviceRow {
    pub device_id: DeviceId,
    pub identity_key: [u8; 32],
    pub kind: DeviceKind,
    pub subject_key: [u8; 32],
    pub credential: Vec<u8>,
    pub not_after: Option<i64>,
}

/// A device as the server holds it, removed or not.
pub struct DeviceRow {
    pub device_id: DeviceId,
    pub identity_key: [u8; 32],
    pub kind: DeviceKind,
    pub subject_key: [u8; 32],
    pub credential: Vec<u8>,
    pub not_after: Option<i64>,
    /// Where its items are queued. Never shown to anyone.
    pub mailbox_id: i64,
    pub last_seen_at: Option<i64>,
    pub removed_at: Option<i64>,
    /// Its account is suspended by the operator (`store::enforcement`).
    pub suspended: bool,
}

/// What a registration did.
pub enum Registered {
    /// A device and its mailbox were made: the mailbox id.
    New(i64),
    /// The device key was already a device of this account, not removed:
    /// that device. Nothing was written.
    Again(DeviceRow),
}

#[async_trait]
pub trait AccountStore: Send + Sync {
    /// Creates the account, its first device, that device's mailbox and its
    /// key packages. `Again` when this device key already made this
    /// account: then no home and no key-log leaf is written. With `home`
    /// (the directory cell's own accounts) and its leaf, the key's account
    /// leaf, the home is recorded and the leaf appended in the same
    /// transaction; without it (any other cell, which told the directory
    /// first), neither. `Conflict`
    /// when the identity key is registered with another device key, the
    /// device's key is registered any other way, or the key lives on
    /// another cell.
    async fn account_create(
        &self,
        device: NewDeviceRow,
        packages: Vec<KeyPackage>,
        home: Option<(String, Leaf)>,
        now: i64,
    ) -> StoreResult<Registered>;

    /// Adds a device, its mailbox and its key packages to an account at
    /// `now`. `NotFound` when there is no such account. `Again` when the
    /// device key is already a device of it, not removed. `Conflict` when
    /// the key is registered any other way.
    async fn device_add(
        &self,
        device: NewDeviceRow,
        packages: Vec<KeyPackage>,
        now: i64,
    ) -> StoreResult<Registered>;

    /// The device with this id, removed ones included: the caller decides
    /// what a removed device may still do.
    async fn device_get(&self, device_id: DeviceId) -> StoreResult<Option<DeviceRow>>;

    /// The account's devices that are not removed, oldest first. Agents are
    /// not among them.
    async fn device_list(&self, identity_key: [u8; 32]) -> StoreResult<Vec<DeviceRow>>;

    /// Whether the cell has an account with this identity key, its devices
    /// all removed or not.
    async fn account_exists(&self, identity_key: [u8; 32]) -> StoreResult<bool>;

    /// Removes a device of the account and returns its mailbox, and purges
    /// the account when no live device is left (`store::purge`). `None`
    /// when the account has no such device that is not already removed; an
    /// agent is not removed this way.
    async fn device_remove(
        &self,
        identity_key: [u8; 32],
        device_id: DeviceId,
        now: i64,
    ) -> StoreResult<Option<i64>>;

    /// Records that the device read its mailbox at `now`.
    async fn device_seen(&self, device_id: DeviceId, now: i64) -> StoreResult<()>;
}

const DEVICE: &str = "SELECT d.device_id, d.identity_key, d.kind, d.subject_key, d.credential, \
     d.not_after, d.last_seen_at, d.removed_at, m.mailbox_id, s.identity_key IS NOT NULL \
     FROM devices d JOIN mailboxes m ON m.device_id = d.device_id \
     LEFT JOIN suspensions s ON s.identity_key = d.identity_key";

fn device_row(row: &Row<'_>) -> rusqlite::Result<DeviceRow> {
    // A row this program wrote always parses; one that does not was edited.
    let unreadable = || rusqlite::Error::InvalidQuery;
    let device_id: String = row.get(0)?;
    let kind: String = row.get(2)?;
    Ok(DeviceRow {
        device_id: device_id.parse().map_err(|_| unreadable())?,
        identity_key: row.get(1)?,
        kind: DeviceKind::parse(&kind).ok_or_else(unreadable)?,
        subject_key: row.get(3)?,
        credential: row.get(4)?,
        not_after: row.get(5)?,
        last_seen_at: row.get(6)?,
        removed_at: row.get(7)?,
        mailbox_id: row.get(8)?,
        suspended: row.get(9)?,
    })
}

/// The answer of a `SELECT EXISTS (..)`.
fn exists<P: Params>(conn: &Connection, sql: &str, params: P) -> rusqlite::Result<bool> {
    conn.query_row(sql, params, |row| row.get(0))
}

fn account_exists_tx(tx: &Transaction<'_>, identity_key: &[u8; 32]) -> rusqlite::Result<bool> {
    let sql = "SELECT EXISTS (SELECT 1 FROM accounts WHERE identity_key = ?1)";
    exists(tx, sql, [identity_key])
}

/// The device `device`'s key is already registered as, when a repeat of
/// its registration may be answered with it: a device of the same identity
/// key, not removed. `Conflict` when the key is registered any other way:
/// under another identity key, as an agent, or removed.
fn same_device_tx(tx: &Transaction<'_>, device: &NewDeviceRow) -> StoreResult<Option<DeviceRow>> {
    let sql = format!("{DEVICE} WHERE d.subject_key = ?1");
    let row = tx.query_row(&sql, [&device.subject_key], device_row);
    let Some(row) = row.optional()? else {
        return Ok(None);
    };
    let same = row.identity_key == device.identity_key
        && row.kind == DeviceKind::Device
        && row.removed_at.is_none();
    if same {
        Ok(Some(row))
    } else {
        Err(StoreError::Conflict)
    }
}

/// The ids of an account's devices that are not removed, oldest first,
/// without `except`. Agents are not among them.
pub(crate) fn live_devices_tx(
    tx: &Transaction<'_>,
    identity_key: &[u8; 32],
    except: Option<&DeviceId>,
) -> rusqlite::Result<Vec<String>> {
    let sql = "SELECT d.device_id FROM devices d JOIN mailboxes m ON m.device_id = d.device_id \
               WHERE d.identity_key = ?1 AND d.kind = 'device' AND d.removed_at IS NULL \
               AND d.device_id IS NOT ?2 ORDER BY m.mailbox_id";
    let except = except.map(DeviceId::to_string);
    let mut statement = tx.prepare(sql)?;
    let rows = statement.query_map(params![identity_key, except], |row| row.get(0))?;
    rows.collect()
}

/// Inserts a device and its mailbox, and returns the mailbox id. `Conflict`
/// when the device's key is registered, to a live device or a removed one.
/// The account's row must exist.
pub(crate) fn insert_device_tx(tx: &Transaction<'_>, device: &NewDeviceRow) -> StoreResult<i64> {
    let sql = "SELECT EXISTS (SELECT 1 FROM devices WHERE subject_key = ?1)";
    if exists(tx, sql, [&device.subject_key])? || tombstoned(tx, &device.subject_key)? {
        return Err(StoreError::Conflict);
    }
    let device_id = device.device_id.to_string();
    let sql = "INSERT INTO devices \
               (device_id, identity_key, kind, subject_key, credential, not_after) \
               VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
    tx.execute(
        sql,
        params![
            device_id,
            device.identity_key,
            device.kind.as_str(),
            device.subject_key,
            device.credential,
            device.not_after,
        ],
    )?;
    let sql = format!("INSERT INTO mailboxes (mailbox_id, device_id) VALUES ({NEXT_MAILBOX}, ?1)");
    tx.execute(&sql, [device_id])?;
    Ok(tx.last_insert_rowid())
}

/// Marks a device removed and deletes its key packages and what waits in
/// its mailbox. Its signature is refused from then on, and nobody can add
/// it to a group. The mailbox row stays: senders name it until the groups'
/// commits remove the device. The home of each group homed elsewhere that
/// it was handed into is told it left, and the cell forgets those groups.
pub(crate) fn remove_device_tx(
    tx: &Transaction<'_>,
    room: &Room,
    device_id: &DeviceId,
    now: i64,
) -> StoreResult<()> {
    let device_id = device_id.to_string();
    let sql = "UPDATE devices SET removed_at = ?1 WHERE device_id = ?2";
    tx.execute(sql, params![now, device_id])?;
    notify_homes_tx(tx, room, &device_id, NoticeKind::Left, now)?;
    release_device_tx(tx, &device_id)?;
    let sql = "DELETE FROM welcome_tickets WHERE ref IN \
               (SELECT ref FROM key_packages WHERE device_id = ?1)";
    tx.execute(sql, [&device_id])?;
    let sql = "DELETE FROM key_packages WHERE device_id = ?1";
    tx.execute(sql, [&device_id])?;
    let sql = "DELETE FROM mailbox_items WHERE mailbox_id = \
               (SELECT mailbox_id FROM mailboxes WHERE device_id = ?1)";
    tx.execute(sql, [&device_id])?;
    let sql = "UPDATE mailboxes SET held_items = 0, held_bytes = 0 WHERE device_id = ?1";
    tx.execute(sql, [&device_id])?;
    // Where its wakes went goes with it (docs/guidelines/push.md P4).
    tx.execute(
        "DELETE FROM push_targets WHERE device_id = ?1",
        [&device_id],
    )?;
    Ok(())
}

#[async_trait]
impl AccountStore for SqliteStore {
    async fn account_create(
        &self,
        device: NewDeviceRow,
        packages: Vec<KeyPackage>,
        home: Option<(String, Leaf)>,
        now: i64,
    ) -> StoreResult<Registered> {
        self.write(move |tx| {
            if let Some(row) = same_device_tx(tx, &device)? {
                return Ok(Registered::Again(row));
            }
            if account_exists_tx(tx, &device.identity_key)? || tombstoned(tx, &device.identity_key)?
            {
                return Err(StoreError::Conflict);
            }
            let sql = "INSERT INTO accounts (identity_key, created_at) VALUES (?1, ?2)";
            tx.execute(sql, params![device.identity_key, now])?;
            if let Some((home, leaf)) = home {
                match home_insert_tx(tx, &device.identity_key, &home)? {
                    HomeInsert::Inserted => {
                        log_append_tx(tx, &leaf, now)?;
                    }
                    HomeInsert::Same => {}
                    HomeInsert::Other => return Err(StoreError::Conflict),
                }
            }
            let mailbox_id = insert_device_tx(tx, &device)?;
            insert_packages_tx(tx, &device.device_id, &packages, None, now)?;
            Ok(Registered::New(mailbox_id))
        })
        .await
    }

    async fn device_add(
        &self,
        device: NewDeviceRow,
        packages: Vec<KeyPackage>,
        now: i64,
    ) -> StoreResult<Registered> {
        self.write(move |tx| {
            if !account_exists_tx(tx, &device.identity_key)? {
                return Err(StoreError::NotFound);
            }
            if let Some(row) = same_device_tx(tx, &device)? {
                return Ok(Registered::Again(row));
            }
            let mailbox_id = insert_device_tx(tx, &device)?;
            insert_packages_tx(tx, &device.device_id, &packages, None, now)?;
            Ok(Registered::New(mailbox_id))
        })
        .await
    }

    async fn device_get(&self, device_id: DeviceId) -> StoreResult<Option<DeviceRow>> {
        self.read(move |conn| {
            let sql = format!("{DEVICE} WHERE d.device_id = ?1");
            let row = conn.query_row(&sql, [device_id.to_string()], device_row);
            Ok(row.optional()?)
        })
        .await
    }

    async fn device_list(&self, identity_key: [u8; 32]) -> StoreResult<Vec<DeviceRow>> {
        self.read(move |conn| {
            // Mailboxes are numbered as their devices are made.
            let sql = format!(
                "{DEVICE} WHERE d.identity_key = ?1 AND d.kind = 'device' \
                 AND d.removed_at IS NULL ORDER BY m.mailbox_id"
            );
            let mut statement = conn.prepare(&sql)?;
            let rows = statement.query_map([identity_key], device_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
    }

    async fn account_exists(&self, identity_key: [u8; 32]) -> StoreResult<bool> {
        self.read(move |conn| {
            let sql = "SELECT EXISTS (SELECT 1 FROM accounts WHERE identity_key = ?1)";
            Ok(conn.query_row(sql, [identity_key], |row| row.get(0))?)
        })
        .await
    }

    async fn device_remove(
        &self,
        identity_key: [u8; 32],
        device_id: DeviceId,
        now: i64,
    ) -> StoreResult<Option<i64>> {
        let room = self.room();
        self.write(move |tx| {
            let sql = "SELECT m.mailbox_id FROM devices d \
                       JOIN mailboxes m ON m.device_id = d.device_id WHERE d.device_id = ?1 \
                       AND d.identity_key = ?2 AND d.kind = 'device' AND d.removed_at IS NULL";
            let mailbox_id: Option<i64> = tx
                .query_row(sql, params![device_id.to_string(), identity_key], |row| {
                    row.get(0)
                })
                .optional()?;
            if mailbox_id.is_some() {
                remove_device_tx(tx, &room, &device_id, now)?;
                purge_if_gone_tx(tx, &room, &identity_key, now)?;
            }
            Ok(mailbox_id)
        })
        .await
    }

    async fn device_seen(&self, device_id: DeviceId, now: i64) -> StoreResult<()> {
        self.write(move |tx| {
            let sql = "UPDATE devices SET last_seen_at = ?1 WHERE device_id = ?2";
            tx.execute(sql, params![now, device_id.to_string()])?;
            Ok(())
        })
        .await
    }
}
