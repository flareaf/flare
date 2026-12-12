//! Answers kept for retries (docs/guidelines/delivery.md D17): a commit, a
//! send and a hand-off each happen once under retry. The work and the row
//! that keeps its answer are written in one transaction, so a key has an
//! answer exactly when its work was done. This is the only reader and
//! writer of `idempotency`.

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::{SqliteStore, StoreResult};

/// What `once_tx` found: a status and a body either way.
pub enum Replay {
    /// The work ran now, and this is its answer.
    First(u16, Vec<u8>),
    /// The key had an answer already. Nothing ran.
    Again(u16, Vec<u8>),
}

#[async_trait]
pub trait IdempotencyStore: Send + Sync {
    /// The answer kept under `(scope, key)`: a status and a body.
    async fn idempotency_get(
        &self,
        scope: String,
        key: String,
    ) -> StoreResult<Option<(u16, Vec<u8>)>>;

    /// Deletes the answers whose scope begins with `prefix` (every answer
    /// for an empty one) kept since before `before`, and returns how many.
    async fn idempotency_expire(&self, prefix: String, before: i64) -> StoreResult<u64>;
}

fn get_tx(conn: &Connection, scope: &str, key: &str) -> StoreResult<Option<(u16, Vec<u8>)>> {
    let sql = "SELECT status, body FROM idempotency WHERE scope = ?1 AND key = ?2";
    let row = conn.query_row(sql, [scope, key], |row| Ok((row.get(0)?, row.get(1)?)));
    Ok(row.optional()?)
}

/// Runs `run` at most once per `(scope, key)`, in the caller's transaction,
/// and keeps its answer; a second call returns the answer and runs nothing.
/// An `Err` from `run`, or from the caller afterwards, rolls the
/// transaction back and leaves no answer: the retry runs the work.
pub(crate) fn once_tx(
    tx: &Transaction<'_>,
    scope: &str,
    key: &str,
    now: i64,
    run: impl FnOnce(&Transaction<'_>) -> StoreResult<(u16, Vec<u8>)>,
) -> StoreResult<Replay> {
    if let Some((status, body)) = get_tx(tx, scope, key)? {
        return Ok(Replay::Again(status, body));
    }
    let (status, body) = run(tx)?;
    let sql = "INSERT INTO idempotency (scope, key, status, body, created_at) \
               VALUES (?1, ?2, ?3, ?4, ?5)";
    tx.execute(sql, params![scope, key, status, body, now])?;
    Ok(Replay::First(status, body))
}

#[async_trait]
impl IdempotencyStore for SqliteStore {
    async fn idempotency_get(
        &self,
        scope: String,
        key: String,
    ) -> StoreResult<Option<(u16, Vec<u8>)>> {
        self.read(move |conn| get_tx(conn, &scope, &key)).await
    }

    async fn idempotency_expire(&self, prefix: String, before: i64) -> StoreResult<u64> {
        self.write(move |tx| {
            let sql = "DELETE FROM idempotency WHERE created_at < ?1 \
                       AND substr(scope, 1, length(?2)) = ?2";
            let deleted = tx.execute(sql, params![before, prefix])?;
            Ok(u64::try_from(deleted).unwrap_or(u64::MAX))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tempfile::TempDir;

    use super::*;
    use crate::store::StoreError;

    type Tested = Result<(), Box<dyn Error>>;

    fn store() -> Result<(TempDir, SqliteStore), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let store = SqliteStore::open(&dir.path().join("flare.db"))?;
        Ok((dir, store))
    }

    /// One piece of work under `(scope, "key")` that counts its runs.
    async fn once(
        store: &SqliteStore,
        scope: &'static str,
        runs: &Arc<AtomicUsize>,
    ) -> StoreResult<Replay> {
        let runs = Arc::clone(runs);
        let work = move |_: &Transaction<'_>| {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok((200, b"answer".to_vec()))
        };
        store
            .write(move |tx| once_tx(tx, scope, "key", 1, work))
            .await
    }

    #[tokio::test]
    async fn once_runs_once_for_two_calls_with_one_key() -> Tested {
        let (_dir, store) = store()?;
        let runs = Arc::new(AtomicUsize::new(0));
        let first = once(&store, "scope", &runs).await?;
        let second = once(&store, "scope", &runs).await?;
        assert!(matches!(first, Replay::First(200, body) if body == b"answer"));
        assert!(matches!(second, Replay::Again(200, body) if body == b"answer"));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_rolled_back_transaction_leaves_no_row() -> Tested {
        let (_dir, store) = store()?;
        let runs = Arc::new(AtomicUsize::new(0));
        // The work succeeds and what follows it in the transaction fails.
        let counted = Arc::clone(&runs);
        let failed: StoreResult<()> = store
            .write(move |tx| {
                once_tx(tx, "scope", "key", 1, |_| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Ok((200, Vec::new()))
                })?;
                Err(StoreError::Conflict)
            })
            .await;
        assert!(matches!(failed, Err(StoreError::Conflict)));
        let kept = store.idempotency_get("scope".into(), "key".into()).await?;
        assert!(kept.is_none());
        // So the retry runs the work.
        let retried = once(&store, "scope", &runs).await?;
        assert!(matches!(retried, Replay::First(..)));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn another_scope_with_the_same_key_runs_again() -> Tested {
        let (_dir, store) = store()?;
        let runs = Arc::new(AtomicUsize::new(0));
        let first = once(&store, "commit:a", &runs).await?;
        let other = once(&store, "commit:b", &runs).await?;
        assert!(matches!(first, Replay::First(..)));
        assert!(matches!(other, Replay::First(..)));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        Ok(())
    }
}
