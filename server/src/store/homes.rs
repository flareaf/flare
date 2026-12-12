//! Homes (docs/guidelines/cells.md C6; ARCHITECTURE.md D14, §9): which cell
//! each account lives on, written by the directory cell alone. A new home
//! and its key-log leaf are one transaction; the only SQL on `homes` is here,
//! with the start step that rebuilds the key log from it (keys.md K5).

use std::sync::PoisonError;

use async_trait::async_trait;
use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};

use super::keylog::log_append_tx;
use super::purge::tombstoned;
use super::{SqliteStore, StoreError, StoreResult};
use crate::auth::tokens::random;
use crate::keylog::leaf::{Leaf, account_input, handle_input, slot_of};
use crate::keylog::vrf_key::VrfKey;

/// What recording a home did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeInsert {
    /// The key had no home: it has this one now.
    Inserted,
    /// The key already lived on this cell. Nothing was written.
    Same,
    /// The key lives on another cell. Nothing was written.
    Other,
}

#[async_trait]
pub trait HomesStore: Send + Sync {
    /// The cell the account with this identity key lives on, if recorded.
    async fn home_get(&self, identity_key: [u8; 32]) -> StoreResult<Option<String>>;

    /// Records `home` for the key and, when it is new, appends `leaf`, the
    /// account's key-log leaf, at `now` in the same transaction.
    async fn home_record(
        &self,
        identity_key: [u8; 32],
        home: String,
        leaf: Leaf,
        now: i64,
    ) -> StoreResult<HomeInsert>;
}

/// Records `home` for the key in the caller's transaction, unless the key
/// has a home already. `Conflict` for a key a purge tombstoned: an account
/// deleted is never made again, on any cell.
pub(crate) fn home_insert_tx(
    tx: &Transaction<'_>,
    identity_key: &[u8; 32],
    home: &str,
) -> StoreResult<HomeInsert> {
    if tombstoned(tx, identity_key)? {
        return Err(StoreError::Conflict);
    }
    let sql = "SELECT home FROM homes WHERE identity_key = ?1";
    let found: Option<String> = tx
        .query_row(sql, [identity_key], |row| row.get(0))
        .optional()?;
    Ok(match found {
        Some(held) if held == home => HomeInsert::Same,
        Some(_) => HomeInsert::Other,
        None => {
            let sql = "INSERT INTO homes (identity_key, home) VALUES (?1, ?2)";
            tx.execute(sql, params![identity_key, home])?;
            HomeInsert::Inserted
        }
    })
}

#[async_trait]
impl HomesStore for SqliteStore {
    async fn home_get(&self, identity_key: [u8; 32]) -> StoreResult<Option<String>> {
        self.read(move |conn| {
            let sql = "SELECT home FROM homes WHERE identity_key = ?1";
            let home = conn.query_row(sql, [identity_key], |row| row.get(0));
            Ok(home.optional()?)
        })
        .await
    }

    async fn home_record(
        &self,
        identity_key: [u8; 32],
        home: String,
        leaf: Leaf,
        now: i64,
    ) -> StoreResult<HomeInsert> {
        self.write(move |tx| {
            let done = home_insert_tx(tx, &identity_key, &home)?;
            if done == HomeInsert::Inserted {
                log_append_tx(tx, &leaf, now)?;
            }
            Ok(done)
        })
        .await
    }
}

impl SqliteStore {
    /// Gives every account that has no home this cell, `home`: the accounts
    /// made before homes were kept. No leaf is appended here:
    /// `key_log_adopt` appends one for every home. Returns how many it
    /// gave. It blocks, and is called once, at start, on the directory cell.
    pub fn homes_adopt(&self, home: &str) -> StoreResult<usize> {
        let conn = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let sql = "INSERT OR IGNORE INTO homes (identity_key, home) \
                   SELECT identity_key, ?1 FROM accounts";
        Ok(conn.execute(sql, [home])?)
    }

    /// Starts the log when it has no leaf (after migration 0021, or on a
    /// new directory), in one transaction: the key leaf, then an account
    /// leaf for every home, then a binding for every handle, whose slot it
    /// records. Each opening is drawn here, as no client sent one. Each
    /// group is appended in the order of its slots: an order by key or by
    /// handle would tell a reader of the leaves how two names sort. Returns
    /// how many accounts and handles it appended. It blocks, and is called
    /// once, at start, on the directory cell.
    pub fn key_log_adopt(&self, vrf: &VrfKey, now: i64) -> StoreResult<(usize, usize)> {
        let mut conn = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        // Immediate: it reads before it writes, and a writer that commits
        // between the two would fail it instead of making it wait.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let sql = "SELECT EXISTS (SELECT 1 FROM log_leaves)";
        if tx.query_row(sql, [], |row| row.get(0))? {
            return Ok((0, 0));
        }
        log_append_tx(&tx, &Leaf::key(&vrf.public()), now)?;
        let slot = |input: &[u8]| {
            let proved = vrf.prove(input);
            let proved = proved.map_err(|_| StoreError::Migration("the VRF proves no slot"));
            proved.map(|(_, output)| slot_of(&output))
        };
        let mut accounts = Vec::new();
        let keys: Vec<[u8; 32]> = rows(&tx, "SELECT identity_key FROM homes", |row| row.get(0))?;
        for key in keys {
            accounts.push((slot(&account_input(&key))?, key));
        }
        let mut handles = Vec::new();
        let sql = "SELECT handle, identity_key FROM handles";
        let held: Vec<(String, [u8; 32])> = rows(&tx, sql, |row| Ok((row.get(0)?, row.get(1)?)))?;
        for (handle, key) in held {
            let slot = slot(&handle_input(&handle))?;
            let sql = "UPDATE handles SET slot = ?1 WHERE handle = ?2";
            tx.execute(sql, params![slot, handle])?;
            handles.push((slot, key));
        }
        accounts.sort_unstable();
        handles.sort_unstable();
        for (slot, key) in &accounts {
            log_append_tx(&tx, &Leaf::account(*slot, random(), *key), now)?;
        }
        for (slot, key) in &handles {
            log_append_tx(&tx, &Leaf::binding(*slot, random(), *key), now)?;
        }
        tx.commit()?;
        Ok((accounts.len(), handles.len()))
    }

    /// Whether the cell holds a handle, a key-log leaf or a VRF key: what
    /// only a directory writes. It blocks, and is called once, at start.
    pub fn holds_directory_rows(&self) -> StoreResult<bool> {
        let conn = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let sql = "SELECT EXISTS (SELECT 1 FROM handles) OR EXISTS (SELECT 1 FROM log_leaves) \
                   OR EXISTS (SELECT 1 FROM cell WHERE vrf_public_key IS NOT NULL)";
        Ok(conn.query_row(sql, [], |row| row.get(0))?)
    }
}

/// Every row `sql` selects, each read by `read`.
fn rows<T>(
    tx: &Transaction<'_>,
    sql: &str,
    read: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> StoreResult<Vec<T>> {
    let mut statement = tx.prepare(sql)?;
    let found = statement.query_map([], read)?;
    Ok(found.collect::<rusqlite::Result<_>>()?)
}
