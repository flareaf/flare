//! Handles and requests to connect (docs/guidelines/keys.md K5, K6, K7;
//! docs/guidelines/delivery.md D1, D10): a handle is a row of `handles`,
//! with its slot in the key log, and every change to one appends its leaf
//! in the same transaction: a binding with the opening the account chose,
//! a tombstone with that binding's opening. A freed handle is held for its
//! last key for 30 days; one the operator removed, or an account's that was
//! purged, is held for no key, and the sweeper lets it go after the same 30
//! days (`handles_freed_expire`). A request is queued in the mailboxes of the
//! account's person devices, in one transaction, and nothing else about it
//! is kept.

use async_trait::async_trait;
use rusqlite::{OptionalExtension, Transaction, params};

use super::keylog::{binding_opening, log_append_tx};
use super::mailbox::enqueue_tx;
use super::{SqliteStore, StoreError, StoreResult, invalid};
use crate::api::delivery::mailbox::ItemKind;
use crate::delivery_metrics::DeliveryCount;
use crate::keylog::leaf::Leaf;

/// How long a freed handle stays its last key's alone (K7).
pub const HOLD_SECS: i64 = 30 * 86_400;

/// What a removal did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removed {
    /// The handle was the account's, and is freed.
    Freed,
    /// The account does not hold the handle. Nothing changed.
    NotHeld,
    /// The opening is not the binding's. Nothing changed.
    WrongOpening,
}

#[async_trait]
pub trait HandleStore: Send + Sync {
    /// Makes `handle` the account's, with `leaf`, its binding at the
    /// handle's slot, freeing the one it held. When it is the account's
    /// already, nothing changes unless `leaf` carries another opening than
    /// the newest binding: then `leaf` is appended. `Conflict` when another
    /// key holds it, or freed it in the last 30 days.
    async fn handle_take(
        &self,
        handle: String,
        identity_key: [u8; 32],
        leaf: Leaf,
        now: i64,
    ) -> StoreResult<()>;

    /// Frees `handle` if this key holds it and `opening` is its binding's.
    /// Nothing changes otherwise.
    async fn handle_remove(
        &self,
        handle: String,
        identity_key: [u8; 32],
        opening: [u8; 32],
        now: i64,
    ) -> StoreResult<Removed>;

    /// Queues `sealed` as a request in the mailbox of every live person
    /// device of the account with this identity key, and returns those
    /// mailboxes: none for an account with no device on this cell.
    async fn request_enqueue(
        &self,
        identity_key: [u8; 32],
        sealed: Vec<u8>,
        now: i64,
    ) -> StoreResult<Vec<i64>>;
}

/// The handle `identity_key` holds and its slot, if any.
pub(crate) fn held_tx(
    tx: &Transaction<'_>,
    identity_key: &[u8; 32],
) -> StoreResult<Option<(String, [u8; 32])>> {
    let sql = "SELECT handle, slot FROM handles WHERE identity_key = ?1";
    let held: Option<(String, Option<[u8; 32]>)> = tx
        .query_row(sql, [identity_key], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    held.map(|(handle, slot)| Ok((handle, slot.ok_or_else(invalid)?)))
        .transpose()
}

/// Frees `handle`, at `slot`, which `identity_key` holds, appends the
/// tombstone with its newest binding's opening, and holds the handle for
/// `held_for`: its last key, or nobody.
pub(crate) fn free_tx(
    tx: &Transaction<'_>,
    (handle, slot): (&str, [u8; 32]),
    identity_key: &[u8; 32],
    held_for: Option<&[u8; 32]>,
    now: i64,
) -> StoreResult<()> {
    let opening = binding_opening(tx, &slot)?.ok_or_else(invalid)?;
    tx.execute("DELETE FROM handles WHERE handle = ?1", [handle])?;
    let sql = "INSERT INTO handles_freed (handle, identity_key, freed_at) VALUES (?1, ?2, ?3) \
               ON CONFLICT (handle) DO UPDATE SET identity_key = ?2, freed_at = ?3";
    tx.execute(sql, params![handle, held_for, now])?;
    log_append_tx(tx, &Leaf::tombstone(slot, opening, *identity_key), now)?;
    Ok(())
}

#[async_trait]
impl HandleStore for SqliteStore {
    async fn handle_take(
        &self,
        handle: String,
        identity_key: [u8; 32],
        leaf: Leaf,
        now: i64,
    ) -> StoreResult<()> {
        self.write(move |tx| {
            let sql = "SELECT identity_key FROM handles WHERE handle = ?1";
            let holder: Option<[u8; 32]> =
                tx.query_row(sql, [&handle], |row| row.get(0)).optional()?;
            match holder {
                Some(key) if key == identity_key => {
                    if binding_opening(tx, &leaf.slot)? != leaf.opening {
                        log_append_tx(tx, &leaf, now)?;
                    }
                    return Ok(());
                }
                Some(_) => return Err(StoreError::Conflict),
                None => {}
            }
            let sql = "SELECT identity_key FROM handles_freed WHERE handle = ?1 AND freed_at > ?2";
            // Held for nobody (`None` inside) is held from everybody.
            let held: Option<Option<[u8; 32]>> = tx
                .query_row(sql, params![handle, now - HOLD_SECS], |row| row.get(0))
                .optional()?;
            if held.is_some_and(|key| key != Some(identity_key)) {
                return Err(StoreError::Conflict);
            }
            tx.execute("DELETE FROM handles_freed WHERE handle = ?1", [&handle])?;
            if let Some((old, slot)) = held_tx(tx, &identity_key)? {
                free_tx(tx, (&old, slot), &identity_key, Some(&identity_key), now)?;
            }
            let sql = "INSERT INTO handles (handle, identity_key, slot) VALUES (?1, ?2, ?3)";
            tx.execute(sql, params![handle, identity_key, leaf.slot])?;
            log_append_tx(tx, &leaf, now)?;
            Ok(())
        })
        .await
    }

    async fn handle_remove(
        &self,
        handle: String,
        identity_key: [u8; 32],
        opening: [u8; 32],
        now: i64,
    ) -> StoreResult<Removed> {
        self.write(move |tx| {
            let Some((held, slot)) = held_tx(tx, &identity_key)? else {
                return Ok(Removed::NotHeld);
            };
            if held != handle {
                return Ok(Removed::NotHeld);
            }
            if binding_opening(tx, &slot)? != Some(opening) {
                return Ok(Removed::WrongOpening);
            }
            free_tx(tx, (&handle, slot), &identity_key, Some(&identity_key), now)?;
            Ok(Removed::Freed)
        })
        .await
    }

    async fn request_enqueue(
        &self,
        identity_key: [u8; 32],
        sealed: Vec<u8>,
        now: i64,
    ) -> StoreResult<Vec<i64>> {
        self.write_delivery(
            DeliveryCount::Queued,
            |ids: &Vec<i64>| u64::try_from(ids.len()).unwrap_or(u64::MAX),
            move |tx| {
                // A suspended account is sent nothing (`store::enforcement`).
                let sql = "SELECT m.mailbox_id FROM devices d \
                           JOIN mailboxes m ON m.device_id = d.device_id \
                           WHERE d.identity_key = ?1 AND d.kind = 'device' \
                           AND d.removed_at IS NULL AND NOT EXISTS (SELECT 1 FROM \
                           suspensions s WHERE s.identity_key = d.identity_key) \
                           ORDER BY m.mailbox_id";
                let ids: Vec<i64> = {
                    let mut statement = tx.prepare(sql)?;
                    let rows = statement.query_map([&identity_key], |row| row.get(0))?;
                    rows.collect::<rusqlite::Result<_>>()?
                };
                for id in &ids {
                    enqueue_tx(tx, *id, ItemKind::Request, None, &sealed, now)?;
                }
                Ok(ids)
            },
        )
        .await
    }
}
