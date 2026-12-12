//! The storage interface and SQLite behind it (ARCHITECTURE.md D9, D16;
//! docs/threesix-lineage.md "Kept as is", G1, G2): only this module runs
//! SQL. `Store` is what the program holds. `SqliteStore` runs every
//! statement on a blocking thread, with one writer, so a write and the
//! number it takes are one transaction and writers never interleave.

pub mod accounts;
pub mod agents;
pub mod blobs;
pub mod challenges;
pub mod enforcement;
pub mod engagements;
pub mod groups;
pub mod handles;
pub mod homes;
pub mod idempotency;
pub mod keylog;
pub mod keys;
pub mod mailbox;
pub mod membership;
pub mod migrate;
pub mod outbox;
pub mod pairings;
pub(crate) mod purge;
pub mod push;
pub mod reach;
pub mod windows;

use std::fmt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use crate::delivery_metrics::{DeliveryCount, DeliveryMetrics};
use crate::refusal::Refusal;

/// How many read-only connections `read` shares.
const READERS: usize = 4;
/// How long a connection waits for a lock before it gives up.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Why storage failed. `NotFound`, `Conflict`, `Full` and `Gone` are how a
/// transaction reports a broken rule, and they roll it back.
#[derive(Debug)]
pub enum StoreError {
    Db(rusqlite::Error),
    /// The blocking thread did not finish.
    Task,
    Migration(&'static str),
    NotFound,
    Conflict,
    /// The write would take something past a bound it has.
    Full,
    /// What the request was checked against is no longer there: a group
    /// the sweeper deleted after its token was read.
    Gone,
    /// The database file is not the one the store opened: gone, emptied or
    /// replaced.
    File(&'static str),
    /// A rule of the request's own that it breaks, named for the caller:
    /// a commit that keeps a revoked agent in its group.
    Refused(Refusal),
}

pub type StoreResult<T> = Result<T, StoreError>;

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Db(error) => write!(f, "storage: {error}"),
            StoreError::Task => f.write_str("storage: the blocking thread did not finish"),
            StoreError::Migration(reason) => write!(f, "storage: {reason}"),
            StoreError::NotFound => f.write_str("storage: not found"),
            StoreError::Conflict => f.write_str("storage: conflict"),
            StoreError::Full => f.write_str("storage: full"),
            StoreError::Gone => f.write_str("storage: gone"),
            StoreError::File(reason) => write!(f, "storage: database file {reason}"),
            StoreError::Refused(refusal) => write!(f, "storage: refused: {}", refusal.code),
        }
    }
}

impl std::error::Error for StoreError {}

/// A row this program could not have written: a value out of its range.
pub(crate) fn invalid() -> StoreError {
    StoreError::Db(rusqlite::Error::InvalidQuery)
}

/// Fence an authenticated write against a device revoked, or a credential
/// that ended, while the request was waiting for the cell's writer
/// (keys.md K1). `now` is the cell's clock, read for this operation.
pub(crate) fn require_live_device(conn: &Connection, device_id: &str, now: i64) -> StoreResult<()> {
    let sql = "SELECT EXISTS (SELECT 1 FROM devices WHERE device_id = ?1 AND removed_at IS NULL \
               AND (not_after IS NULL OR not_after > ?2))";
    let live = conn.query_row(sql, rusqlite::params![device_id, now], |row| row.get(0))?;
    if live {
        Ok(())
    } else {
        Err(StoreError::Refused(crate::refusal::SIGNATURE))
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> StoreError {
        StoreError::Db(error)
    }
}

/// What the program holds: every area's operations. An area declares its
/// own trait in `store/<area>.rs`, implements it for `SqliteStore` with
/// `write` or `read`, and joins the list here.
#[async_trait::async_trait]
pub trait Store:
    accounts::AccountStore
    + agents::AgentStore
    + blobs::BlobStore
    + challenges::ChallengeStore
    + engagements::EngagementStore
    + enforcement::EnforcementStore
    + groups::GroupStore
    + handles::HandleStore
    + homes::HomesStore
    + idempotency::IdempotencyStore
    + keys::KeyStore
    + keylog::KeyLogStore
    + mailbox::MailboxStore
    + membership::MembershipStore
    + outbox::OutboxStore
    + pairings::PairingStore
    + push::PushStore
    + reach::ReachStore
    + windows::WindowStore
    + Send
    + Sync
    + 'static
{
    /// Checks that the database file is still the one opened, by its path
    /// alone, and reads one page: the monitor's storage check
    /// (docs/guidelines/observability.md O5). A reader may answer from its
    /// own memory when the file is gone, so the file is looked at first.
    async fn ping(&self) -> StoreResult<()>;
}

#[async_trait::async_trait]
impl Store for SqliteStore {
    async fn ping(&self) -> StoreResult<()> {
        let (path, inode) = (self.path.clone(), self.inode);
        self.read(move |conn| {
            // A stat, never an open: closing a second descriptor of the
            // file would drop SQLite's locks on it.
            let found = std::fs::metadata(&*path).map_err(|_| StoreError::File("is gone"))?;
            if found.ino() != inode {
                return Err(StoreError::File("was replaced"));
            }
            if found.len() == 0 {
                return Err(StoreError::File("is empty"));
            }
            // `SELECT 1` reads no page; this reads the schema's.
            let sql = "SELECT count(*) FROM sqlite_master";
            Ok(conn.query_row(sql, [], |_| Ok(()))?)
        })
        .await
    }
}

/// One SQLite file in WAL mode: one connection that writes, a few that
/// read.
#[derive(Clone)]
pub struct SqliteStore {
    writer: Arc<Mutex<Connection>>,
    readers: Arc<Vec<Mutex<Connection>>>,
    next: Arc<AtomicUsize>,
    was_new: bool,
    delivery_metrics: Option<Arc<DeliveryMetrics>>,
    /// The file opened, and its inode then: `ping` checks it is the same.
    path: Arc<PathBuf>,
    inode: u64,
    /// The peers the outbox holds rows for, and its cap for each
    /// (`outbox::Room`).
    outbox_peers: Arc<[String]>,
    outbox_max_bytes: i64,
}

struct DeliveryWrite<T> {
    count: DeliveryCount,
    amount: fn(&T) -> u64,
}

impl SqliteStore {
    /// Opens the database at `path`, creating it and applying migrations as
    /// needed. It blocks, and is called once, at start.
    pub fn open(path: &Path) -> StoreResult<SqliteStore> {
        let mut writer = Connection::open(path)?;
        writer.pragma_update(None, "journal_mode", "WAL")?;
        configure(&writer)?;
        let was_new = migrate::version(&writer)? == 0;
        migrate::apply(&mut writer)?;

        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut readers = Vec::with_capacity(READERS);
        for _ in 0..READERS {
            let reader = Connection::open_with_flags(path, flags)?;
            configure(&reader)?;
            readers.push(Mutex::new(reader));
        }
        let inode = std::fs::metadata(path)
            .map_err(|_| StoreError::File("cannot be read"))?
            .ino();
        Ok(SqliteStore {
            writer: Arc::new(Mutex::new(writer)),
            readers: Arc::new(readers),
            next: Arc::new(AtomicUsize::new(0)),
            was_new,
            delivery_metrics: None,
            path: Arc::new(path.to_path_buf()),
            inode,
            outbox_peers: Arc::from([]),
            outbox_max_bytes: i64::try_from(outbox::OUTBOX_MAX_BYTES).unwrap_or(i64::MAX),
        })
    }

    pub(crate) fn with_delivery_metrics(mut self, metrics: Option<Arc<DeliveryMetrics>>) -> Self {
        self.delivery_metrics = metrics;
        self
    }

    /// Whether `open` found a database that had never been migrated.
    pub fn was_new(&self) -> bool {
        self.was_new
    }

    /// Whether `public_key` is the cell key this database belongs to. The
    /// first key it is asked about becomes that key. It blocks, and is
    /// called once, at start.
    pub fn pin_cell_key(&self, public_key: &[u8; 32]) -> StoreResult<bool> {
        let conn = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let sql = "INSERT OR IGNORE INTO cell (id, public_key) VALUES (1, ?1)";
        conn.execute(sql, [public_key])?;
        let pinned: [u8; 32] =
            conn.query_row("SELECT public_key FROM cell", [], |row| row.get(0))?;
        Ok(&pinned == public_key)
    }

    /// The VRF public key this database is pinned to, after pinning
    /// `public_key` when it is given and none is. It blocks, and is called
    /// once, at start, on the directory.
    pub fn pin_vrf_key(&self, public_key: Option<&[u8; 32]>) -> StoreResult<Option<[u8; 32]>> {
        let conn = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(public_key) = public_key {
            let sql = "UPDATE cell SET vrf_public_key = ?1 WHERE vrf_public_key IS NULL";
            conn.execute(sql, [public_key])?;
        }
        let sql = "SELECT vrf_public_key FROM cell";
        Ok(conn.query_row(sql, [], |row| row.get(0))?)
    }

    /// Whether the key log holds a leaf. It blocks, and is called once, at
    /// start.
    pub fn holds_log_leaves(&self) -> StoreResult<bool> {
        let conn = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let sql = "SELECT EXISTS (SELECT 1 FROM log_leaves)";
        Ok(conn.query_row(sql, [], |row| row.get(0))?)
    }

    /// Runs `f` in one transaction on the writer. `Ok` commits; an `Err`
    /// rolls back and is returned. Writers run one at a time.
    pub async fn write<T, F>(&self, f: F) -> StoreResult<T>
    where
        F: FnOnce(&Transaction<'_>) -> StoreResult<T> + Send + 'static,
        T: Send + 'static,
    {
        self.transact(f, None).await
    }

    /// A mailbox write counted only on commit. The amount is zero for a replay.
    pub(crate) async fn write_delivery<T, F>(
        &self,
        count: DeliveryCount,
        amount: fn(&T) -> u64,
        f: F,
    ) -> StoreResult<T>
    where
        F: FnOnce(&Transaction<'_>) -> StoreResult<T> + Send + 'static,
        T: Send + 'static,
    {
        self.transact(f, Some(DeliveryWrite { count, amount }))
            .await
    }

    async fn transact<T, F>(&self, f: F, delivery: Option<DeliveryWrite<T>>) -> StoreResult<T>
    where
        F: FnOnce(&Transaction<'_>) -> StoreResult<T> + Send + 'static,
        T: Send + 'static,
    {
        let writer = Arc::clone(&self.writer);
        let observation = delivery.and_then(|delivery| {
            self.delivery_metrics
                .as_ref()
                .map(|metrics| (delivery, Arc::clone(metrics)))
        });
        let job = move || {
            let mut conn = writer.lock().unwrap_or_else(PoisonError::into_inner);
            // Immediate: take the write lock at the start. A transaction
            // that reads first and writes later can fail instead of waiting.
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let value = f(&tx)?;
            let commit = observation
                .as_ref()
                .and_then(|(write, metrics)| metrics.reserve(write.count, (write.amount)(&value)));
            tx.commit()?;
            if let Some(commit) = commit {
                commit.committed();
            }
            Ok(value)
        };
        tokio::task::spawn_blocking(job)
            .await
            .map_err(|_| StoreError::Task)?
    }

    /// Runs `f` on a read-only connection.
    pub async fn read<T, F>(&self, f: F) -> StoreResult<T>
    where
        F: FnOnce(&Connection) -> StoreResult<T> + Send + 'static,
        T: Send + 'static,
    {
        let readers = Arc::clone(&self.readers);
        let turn = self.next.fetch_add(1, Ordering::Relaxed);
        let job = move || {
            let reader = &readers[turn % readers.len()];
            f(&reader.lock().unwrap_or_else(PoisonError::into_inner))
        };
        tokio::task::spawn_blocking(job)
            .await
            .map_err(|_| StoreError::Task)?
    }

    /// How many migrations the database has had.
    pub async fn schema_version(&self) -> StoreResult<usize> {
        self.read(migrate::version).await
    }
}

/// Every connection's settings. `secure_delete` is `FAST`: a deleted row's
/// bytes (an acknowledged message, a token taken once) are zeroed where
/// that costs no extra write, so a copy of the file holds less of them.
fn configure(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.pragma_update(None, "secure_delete", "FAST")?;
    conn.busy_timeout(BUSY_TIMEOUT)
}
