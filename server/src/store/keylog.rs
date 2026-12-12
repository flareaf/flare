//! The key log's rows (docs/guidelines/keys.md K5, K6): a leaf is inserted
//! with the next index inside the caller's transaction, with the hash of
//! every complete subtree it finishes, and no hash is changed or deleted;
//! a purge clears the key and the opening a row keeps beside its leaf
//! (`store::purge`). A view of the log is read in one snapshot and covers
//! only leaves appended at or before the time it is asked for. Leaves are
//! served; their rows hold no handle.

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::{SqliteStore, StoreError, StoreResult, invalid};
use crate::keylog::leaf::{Kind, Leaf, WIRE_LEN, wire};
use crate::keylog::tree::{self, Hash, Subtrees};

/// The log as it stood at one time, read together.
#[derive(Debug)]
pub struct LogView {
    /// How many leaves were appended at or before that time.
    pub size: u64,
    pub root: Hash,
    /// The proof from the size asked for: `None` when it is past `size`.
    pub consistency: Option<Vec<Hash>>,
}

/// The newest leaf at a slot in a view of the log, with its proof.
#[derive(Debug)]
pub struct Found {
    pub kind: Kind,
    pub opening: Option<[u8; 32]>,
    pub identity_key: Option<[u8; 32]>,
    /// The leaf's position in the log.
    pub index: u64,
    pub log: LogView,
    /// The leaf's inclusion path in `log`.
    pub inclusion: Vec<Hash>,
}

/// A page of the log: the leaves from `start` and what comes before them.
#[derive(Debug)]
pub struct LogPage {
    pub size: u64,
    pub root: Hash,
    /// The roots of the complete subtrees of the first `start` leaves,
    /// largest first.
    pub frontier: Vec<Hash>,
    /// Each leaf's kind, slot and commitment.
    pub leaves: Vec<[u8; WIRE_LEN]>,
}

#[async_trait]
pub trait KeyLogStore: Send + Sync {
    /// The log of the leaves appended at or before `settled`, and the proof
    /// that it extends the log of size `from` when that is given.
    async fn log_view(&self, settled: i64, from: Option<u64>) -> StoreResult<LogView>;

    /// How many leaves were appended at or before `settled`.
    async fn log_size(&self, settled: i64) -> StoreResult<u64>;

    /// The newest leaf at `slot` among those appended at or before
    /// `settled`, with the view and its proof; none when there is none.
    /// `from` is as in `log_view`.
    async fn log_find(
        &self,
        slot: [u8; 32],
        settled: i64,
        from: Option<u64>,
    ) -> StoreResult<Option<Found>>;

    /// The leaves appended at or before `settled` from `start`, at most
    /// `count`, with the frontier of `start`; none when `start` is past
    /// them.
    async fn log_page(&self, settled: i64, start: u64, count: u64) -> StoreResult<Option<LogPage>>;
}

/// The subtrees the database keeps: a leaf's hash in `log_leaves`, every
/// complete subtree above the leaves in `log_nodes`.
pub(crate) struct Stored<'c>(pub &'c Connection);

impl Subtrees for Stored<'_> {
    type Error = StoreError;

    fn subtree(&mut self, level: u32, index: u64) -> StoreResult<Hash> {
        let index = signed(index)?;
        let hash = if level == 0 {
            let sql = "SELECT leaf_hash FROM log_leaves WHERE idx = ?1";
            self.0
                .prepare_cached(sql)?
                .query_row([index], |row| row.get(0))?
        } else {
            let sql = "SELECT hash FROM log_nodes WHERE level = ?1 AND idx = ?2";
            self.0
                .prepare_cached(sql)?
                .query_row(params![level, index], |row| row.get(0))?
        };
        Ok(hash)
    }
}

fn unsigned(value: i64) -> StoreResult<u64> {
    u64::try_from(value).map_err(|_| invalid())
}

fn signed(value: u64) -> StoreResult<i64> {
    i64::try_from(value).map_err(|_| invalid())
}

/// Appends `leaf`, and the hash of every subtree it completes, and returns
/// its index. The index follows the last one, so the log has no gaps:
/// there is one writer, and this runs in its transaction. The time
/// recorded never goes back, even when the clock does.
pub(crate) fn log_append_tx(tx: &Transaction<'_>, leaf: &Leaf, now: i64) -> StoreResult<u64> {
    let sql = "SELECT COALESCE((SELECT MAX(idx) FROM log_leaves) + 1, 0), \
               MAX(?1, COALESCE((SELECT MAX(appended_at) FROM log_leaves), ?1))";
    let (idx, at): (i64, i64) = tx.query_row(sql, [now], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let leaf_hash = leaf.hash();
    let sql = "INSERT INTO log_leaves (idx, leaf_hash, kind, slot, commitment, opening, \
               identity_key, appended_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";
    let kind = leaf.kind as u8;
    let row = params![
        idx,
        leaf_hash,
        kind,
        leaf.slot,
        leaf.commitment,
        leaf.opening,
        leaf.identity_key,
        at
    ];
    tx.execute(sql, row)?;
    let index = unsigned(idx)?;
    let (mut level, mut at, mut hash) = (0u32, index, leaf_hash);
    while at & 1 == 1 {
        let left = Stored(tx).subtree(level, at - 1)?;
        hash = tree::node(&left, &hash);
        (level, at) = (level + 1, at >> 1);
        let sql = "INSERT INTO log_nodes (level, idx, hash) VALUES (?1, ?2, ?3)";
        tx.prepare_cached(sql)?
            .execute(params![level, signed(at)?, hash])?;
    }
    Ok(index)
}

/// The opening of the newest binding at `slot`, if there is one.
pub(crate) fn binding_opening(conn: &Connection, slot: &[u8; 32]) -> StoreResult<Option<[u8; 32]>> {
    let sql = "SELECT opening FROM log_leaves WHERE slot = ?1 AND kind = ?2 \
               ORDER BY idx DESC LIMIT 1";
    let opening: Option<Option<[u8; 32]>> = conn
        .query_row(sql, params![slot, Kind::Binding as u8], |row| row.get(0))
        .optional()?;
    Ok(opening.flatten())
}

/// How many leaves were appended at or before `settled`.
pub(crate) fn settled_size(conn: &Connection, settled: i64) -> StoreResult<u64> {
    let sql = "SELECT idx FROM log_leaves WHERE appended_at <= ?1 \
               ORDER BY appended_at DESC, idx DESC LIMIT 1";
    let last: Option<i64> = conn
        .query_row(sql, [settled], |row| row.get(0))
        .optional()?;
    last.map_or(Ok(0), |idx| Ok(unsigned(idx)? + 1))
}

/// The view of `KeyLogStore::log_view`, read on `conn`.
pub(crate) fn view_in(conn: &Connection, settled: i64, from: Option<u64>) -> StoreResult<LogView> {
    let size = settled_size(conn, settled)?;
    let mut nodes = Stored(conn);
    let root = tree::root_of(&mut nodes, size)?;
    let consistency = match from {
        Some(first) => tree::consistency_of(&mut nodes, first, size)?,
        None => Some(Vec::new()),
    };
    Ok(LogView {
        size,
        root,
        consistency,
    })
}

/// The newest leaf at `slot` in the view, read on `conn`. Leaves under the
/// size never change, so the reads that follow agree with it without a
/// transaction.
fn find_in(
    conn: &Connection,
    slot: [u8; 32],
    settled: i64,
    from: Option<u64>,
) -> StoreResult<Option<Found>> {
    let log = view_in(conn, settled, from)?;
    let sql = "SELECT idx, kind, opening, identity_key FROM log_leaves \
               WHERE slot = ?1 AND idx < ?2 ORDER BY idx DESC LIMIT 1";
    type Row = (i64, u8, Option<[u8; 32]>, Option<[u8; 32]>);
    let newest: Option<Row> = conn
        .query_row(sql, params![slot, signed(log.size)?], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .optional()?;
    let Some((idx, kind, opening, identity_key)) = newest else {
        return Ok(None);
    };
    let index = unsigned(idx)?;
    let inclusion = tree::inclusion_of(&mut Stored(conn), index, log.size)?;
    Ok(Some(Found {
        kind: Kind::from_u8(kind).ok_or_else(invalid)?,
        opening,
        identity_key,
        index,
        log,
        inclusion: inclusion.ok_or_else(invalid)?,
    }))
}

/// The page of `KeyLogStore::log_page`, read on `conn`. The frontier of
/// `start` is, for each set bit `2^k` of it from the highest, the subtree
/// of level `k` that begins where the one before it ended.
fn page_in(
    conn: &Connection,
    settled: i64,
    start: u64,
    count: u64,
) -> StoreResult<Option<LogPage>> {
    let LogView { size, root, .. } = view_in(conn, settled, None)?;
    if start > size {
        return Ok(None);
    }
    let mut nodes = Stored(conn);
    let mut frontier = Vec::new();
    let mut offset = 0u64;
    for level in (0..u64::BITS).rev() {
        let width = 1u64 << level;
        if start & width != 0 {
            frontier.push(nodes.subtree(level, offset >> level)?);
            offset += width;
        }
    }
    let end = size.min(start.saturating_add(count));
    let sql = "SELECT kind, slot, commitment FROM log_leaves \
               WHERE idx >= ?1 AND idx < ?2 ORDER BY idx";
    let mut statement = conn.prepare_cached(sql)?;
    let rows = statement.query_map(params![signed(start)?, signed(end)?], |row| {
        let (kind, slot, commitment): (u8, [u8; 32], [u8; 32]) =
            (row.get(0)?, row.get(1)?, row.get(2)?);
        Ok(wire(kind, &slot, &commitment))
    })?;
    let leaves = rows.collect::<rusqlite::Result<_>>()?;
    Ok(Some(LogPage {
        size,
        root,
        frontier,
        leaves,
    }))
}

#[async_trait]
impl KeyLogStore for SqliteStore {
    async fn log_view(&self, settled: i64, from: Option<u64>) -> StoreResult<LogView> {
        self.read(move |conn| view_in(conn, settled, from)).await
    }

    async fn log_size(&self, settled: i64) -> StoreResult<u64> {
        self.read(move |conn| settled_size(conn, settled)).await
    }

    async fn log_find(
        &self,
        slot: [u8; 32],
        settled: i64,
        from: Option<u64>,
    ) -> StoreResult<Option<Found>> {
        self.read(move |conn| find_in(conn, slot, settled, from))
            .await
    }

    async fn log_page(&self, settled: i64, start: u64, count: u64) -> StoreResult<Option<LogPage>> {
        self.read(move |conn| page_in(conn, settled, start, count))
            .await
    }
}
