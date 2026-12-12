//! Challenge nonces (docs/guidelines/keys.md K1): the nonce a request
//! signature carries. It lasts a few minutes and signs one request. One the
//! cell gives out in an answer is bound to the device it answered, and only
//! that device's key may sign with it.

use async_trait::async_trait;
use rusqlite::params;

use super::{SqliteStore, StoreResult};

#[async_trait]
pub trait ChallengeStore: Send + Sync {
    /// Records a nonce, good until `expires_at`: for `keyid` alone, or for
    /// whichever key signs with it first when `keyid` is `None`.
    async fn challenge_create(
        &self,
        nonce: String,
        expires_at: i64,
        keyid: Option<String>,
    ) -> StoreResult<()>;

    /// Records `nonces`, each good until `expires_at` and for `keyid`
    /// alone, in one write: the batch a peer cell asks for.
    async fn challenges_create(
        &self,
        nonces: Vec<String>,
        expires_at: i64,
        keyid: String,
    ) -> StoreResult<()>;

    /// Uses `nonce` up for `keyid` at `now`, and says whether it could: the
    /// nonce exists, has not ended, and is this key's or nobody's. A second
    /// use finds nothing. With `next`, a nonce and when it ends, the same
    /// write records it as `keyid`'s.
    async fn challenge_use(
        &self,
        nonce: String,
        keyid: String,
        now: i64,
        next: Option<(String, i64)>,
    ) -> StoreResult<bool>;

    /// Deletes the nonces that have ended. Returns how many.
    async fn challenge_expire(&self, now: i64) -> StoreResult<u64>;
}

#[async_trait]
impl ChallengeStore for SqliteStore {
    async fn challenge_create(
        &self,
        nonce: String,
        expires_at: i64,
        keyid: Option<String>,
    ) -> StoreResult<()> {
        self.write(move |tx| {
            let sql = "INSERT INTO challenges (nonce, expires_at, keyid) VALUES (?1, ?2, ?3)";
            tx.execute(sql, params![nonce, expires_at, keyid])?;
            Ok(())
        })
        .await
    }

    async fn challenges_create(
        &self,
        nonces: Vec<String>,
        expires_at: i64,
        keyid: String,
    ) -> StoreResult<()> {
        self.write(move |tx| {
            let sql = "INSERT INTO challenges (nonce, expires_at, keyid) VALUES (?1, ?2, ?3)";
            let mut statement = tx.prepare_cached(sql)?;
            for nonce in nonces {
                statement.execute(params![nonce, expires_at, keyid])?;
            }
            Ok(())
        })
        .await
    }

    async fn challenge_use(
        &self,
        nonce: String,
        keyid: String,
        now: i64,
        next: Option<(String, i64)>,
    ) -> StoreResult<bool> {
        self.write(move |tx| {
            let sql = "DELETE FROM challenges WHERE nonce = ?1 AND expires_at > ?2 \
                       AND (keyid IS NULL OR keyid = ?3)";
            if tx.execute(sql, params![nonce, now, keyid])? == 0 {
                return Ok(false);
            }
            if let Some((next, expires_at)) = next {
                let sql = "INSERT INTO challenges (nonce, expires_at, keyid) VALUES (?1, ?2, ?3)";
                tx.execute(sql, params![next, expires_at, keyid])?;
            }
            Ok(true)
        })
        .await
    }

    async fn challenge_expire(&self, now: i64) -> StoreResult<u64> {
        self.write(move |tx| {
            let sql = "DELETE FROM challenges WHERE expires_at <= ?1";
            let deleted = tx.execute(sql, [now])?;
            Ok(u64::try_from(deleted).unwrap_or(u64::MAX))
        })
        .await
    }
}
