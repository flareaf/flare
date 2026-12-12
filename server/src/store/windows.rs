//! Link windows (docs/guidelines/keys.md K8): a row per window, `waiting`
//! until one device's sealed offer turns it `offered`. Whether the offer is
//! the first, and whether the window has ended, are decided in the
//! transaction that stores it. Nothing records which device left it.

use async_trait::async_trait;
use rusqlite::{OptionalExtension, params};

use super::{SqliteStore, StoreResult};
use crate::address::WindowId;

/// A window as stored. `expires_at` is in unix seconds; a window has ended
/// when it is at or before now.
#[derive(Debug)]
pub struct WindowRow {
    pub offered: bool,
    pub sealed: Option<Vec<u8>>,
    pub expires_at: i64,
}

/// What became of an offer.
#[derive(Debug, PartialEq, Eq)]
pub enum OfferOutcome {
    Stored,
    Unknown,
    Expired,
    AlreadyOffered,
}

#[async_trait]
pub trait WindowStore: Send + Sync {
    /// Records a window, `waiting` until `expires_at`.
    async fn window_open(&self, id: WindowId, expires_at: i64) -> StoreResult<()>;

    /// The window, if there is one.
    async fn window_get(&self, id: WindowId) -> StoreResult<Option<WindowRow>>;

    /// Stores `sealed` as the window's one offer, if it is waiting and has
    /// not ended at `now`.
    async fn window_offer(
        &self,
        id: WindowId,
        sealed: Vec<u8>,
        now: i64,
    ) -> StoreResult<OfferOutcome>;

    /// Deletes the windows that ended before `before`. Returns how many.
    async fn windows_expire(&self, before: i64) -> StoreResult<u64>;
}

#[async_trait]
impl WindowStore for SqliteStore {
    async fn window_open(&self, id: WindowId, expires_at: i64) -> StoreResult<()> {
        self.write(move |tx| {
            let sql = "INSERT INTO link_windows (window_id, state, expires_at) \
                       VALUES (?1, 'waiting', ?2)";
            tx.execute(sql, params![id.to_string(), expires_at])?;
            Ok(())
        })
        .await
    }

    async fn window_get(&self, id: WindowId) -> StoreResult<Option<WindowRow>> {
        self.read(move |conn| {
            let sql = "SELECT state, sealed, expires_at FROM link_windows WHERE window_id = ?1";
            let row = conn.query_row(sql, [id.to_string()], |row| {
                Ok(WindowRow {
                    offered: row.get::<_, String>(0)? == "offered",
                    sealed: row.get(1)?,
                    expires_at: row.get(2)?,
                })
            });
            Ok(row.optional()?)
        })
        .await
    }

    async fn window_offer(
        &self,
        id: WindowId,
        sealed: Vec<u8>,
        now: i64,
    ) -> StoreResult<OfferOutcome> {
        self.write(move |tx| {
            let id = id.to_string();
            let sql = "UPDATE link_windows SET state = 'offered', sealed = ?2 \
                       WHERE window_id = ?1 AND state = 'waiting' AND expires_at > ?3";
            if tx.execute(sql, params![id, sealed, now])? == 1 {
                return Ok(OfferOutcome::Stored);
            }
            // Nothing changed: say why, from the same transaction.
            let sql = "SELECT state, expires_at FROM link_windows WHERE window_id = ?1";
            let found: Option<(String, i64)> = tx
                .query_row(sql, [&id], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            Ok(match found {
                None => OfferOutcome::Unknown,
                Some((_, expires_at)) if expires_at <= now => OfferOutcome::Expired,
                Some(_) => OfferOutcome::AlreadyOffered,
            })
        })
        .await
    }

    async fn windows_expire(&self, before: i64) -> StoreResult<u64> {
        self.write(move |tx| {
            let deleted = tx.execute("DELETE FROM link_windows WHERE expires_at < ?1", [before])?;
            Ok(u64::try_from(deleted).unwrap_or(u64::MAX))
        })
        .await
    }
}
