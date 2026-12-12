//! The operator's enforcement (docs/guidelines/keys.md K1, K7;
//! docs/guidelines/agents.md A4; docs/guidelines/delivery.md D9), run on the
//! cell by `flare-server admin`. A suspended account is a row of
//! `suspensions`: its devices' signatures and its agents' tokens are
//! refused with `account_suspended`, nothing is queued for its devices, and
//! they read nothing more. A send into a group carries no sender (D9), so
//! what a suspended device sends with a group's delivery token is not told
//! apart; the members' next commit that removes it ends that. A handle the
//! operator removes is freed with a tombstone leaf and held for nobody for
//! 30 days. An agent the operator revokes is revoked as its sponsor would.

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, params};

use super::agents::revoke_tx;
use super::handles::{HOLD_SECS, free_tx};
use super::{SqliteStore, StoreError, StoreResult};
use crate::address::AgentId;

/// Whether the account of the device whose row is `d` is suspended: a
/// condition for a query that joins `devices d`.
pub(crate) const NOT_SUSPENDED: &str =
    "NOT EXISTS (SELECT 1 FROM suspensions s WHERE s.identity_key = d.identity_key)";

/// Whether the mailbox belongs to a device or an agent of a suspended
/// account: nothing is queued for it.
pub(crate) fn mailbox_suspended(conn: &Connection, mailbox_id: i64) -> rusqlite::Result<bool> {
    let sql = "SELECT EXISTS (SELECT 1 FROM mailboxes m \
               JOIN devices d ON d.device_id = m.device_id \
               JOIN suspensions s ON s.identity_key = d.identity_key \
               WHERE m.mailbox_id = ?1)";
    conn.query_row(sql, [mailbox_id], |row| row.get(0))
}

#[async_trait]
pub trait EnforcementStore: Send + Sync {
    /// Suspends the account at `now`. Whether it was not suspended before;
    /// `NotFound` when the cell has no such account.
    async fn account_suspend(&self, identity_key: [u8; 32], now: i64) -> StoreResult<bool>;

    /// Lifts the account's suspension. Whether it was suspended.
    async fn account_unsuspend(&self, identity_key: [u8; 32]) -> StoreResult<bool>;

    /// Whether the account is suspended.
    async fn account_suspended(&self, identity_key: [u8; 32]) -> StoreResult<bool>;

    /// The identity key that holds `handle` on this cell, if any.
    async fn handle_holder(&self, handle: String) -> StoreResult<Option<[u8; 32]>>;

    /// Frees `handle` with its tombstone leaf, whoever holds it, and holds
    /// it for nobody for 30 days. Whether anybody held it.
    async fn handle_withdraw(&self, handle: String, now: i64) -> StoreResult<bool>;

    /// Revokes the agent as its sponsor would, and returns its mailbox:
    /// `None` when it was already revoked, `NotFound` when there is none.
    async fn agent_revoke_operator(&self, agent_id: AgentId, now: i64) -> StoreResult<Option<i64>>;

    /// Deletes every hold on a freed handle that ended by `now` (K7).
    /// Returns how many.
    async fn handles_freed_expire(&self, now: i64) -> StoreResult<u64>;
}

#[async_trait]
impl EnforcementStore for SqliteStore {
    async fn account_suspend(&self, identity_key: [u8; 32], now: i64) -> StoreResult<bool> {
        self.write(move |tx| {
            let sql = "SELECT EXISTS (SELECT 1 FROM accounts WHERE identity_key = ?1)";
            if !tx.query_row(sql, [identity_key], |row| row.get::<_, bool>(0))? {
                return Err(StoreError::NotFound);
            }
            let sql = "INSERT OR IGNORE INTO suspensions (identity_key, suspended_at) \
                       VALUES (?1, ?2)";
            Ok(tx.execute(sql, params![identity_key, now])? == 1)
        })
        .await
    }

    async fn account_unsuspend(&self, identity_key: [u8; 32]) -> StoreResult<bool> {
        self.write(move |tx| {
            let sql = "DELETE FROM suspensions WHERE identity_key = ?1";
            Ok(tx.execute(sql, [identity_key])? == 1)
        })
        .await
    }

    async fn account_suspended(&self, identity_key: [u8; 32]) -> StoreResult<bool> {
        self.read(move |conn| {
            let sql = "SELECT EXISTS (SELECT 1 FROM suspensions WHERE identity_key = ?1)";
            Ok(conn.query_row(sql, [identity_key], |row| row.get(0))?)
        })
        .await
    }

    async fn handle_holder(&self, handle: String) -> StoreResult<Option<[u8; 32]>> {
        self.read(move |conn| {
            let sql = "SELECT identity_key FROM handles WHERE handle = ?1";
            Ok(conn.query_row(sql, [handle], |row| row.get(0)).optional()?)
        })
        .await
    }

    async fn handle_withdraw(&self, handle: String, now: i64) -> StoreResult<bool> {
        self.write(move |tx| {
            let sql = "SELECT identity_key, slot FROM handles WHERE handle = ?1";
            let held: Option<([u8; 32], Option<[u8; 32]>)> = tx
                .query_row(sql, [&handle], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            let Some((holder, slot)) = held else {
                return Ok(false);
            };
            let slot = slot.ok_or_else(super::invalid)?;
            free_tx(tx, (&handle, slot), &holder, None, now)?;
            Ok(true)
        })
        .await
    }

    async fn agent_revoke_operator(&self, agent_id: AgentId, now: i64) -> StoreResult<Option<i64>> {
        let room = self.room();
        self.write(move |tx| revoke_tx(tx, &room, &agent_id.to_string(), None, now))
            .await
    }

    async fn handles_freed_expire(&self, now: i64) -> StoreResult<u64> {
        self.write(move |tx| {
            let sql = "DELETE FROM handles_freed WHERE freed_at <= ?1";
            let gone = tx.execute(sql, [now - HOLD_SECS])?;
            Ok(u64::try_from(gone).unwrap_or(u64::MAX))
        })
        .await
    }
}
