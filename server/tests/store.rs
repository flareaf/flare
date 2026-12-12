//! The SQLite store and what start-up asks of it (ARCHITECTURE.md D9, D16):
//! migrations run once, a failed write leaves nothing, writers run one at a
//! time, and a database never starts without the cell key it was made with.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use flare_server::config::{Config, ConfigError};
use flare_server::state::{AppState, Clock, StartError};
use flare_server::store::migrate::{self, MIGRATIONS};
use flare_server::store::{SqliteStore, StoreError};
use rusqlite::Connection;
use tempfile::TempDir;

/// A store in a temp directory with one scratch table, `t (n INTEGER)`.
async fn scratch() -> (TempDir, SqliteStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("flare.db")).unwrap();
    let create = store.write(|tx| Ok(tx.execute_batch("CREATE TABLE t (n INTEGER)")?));
    create.await.unwrap();
    (dir, store)
}

async fn insert(store: &SqliteStore, n: i64) {
    let insert = store.write(move |tx| Ok(tx.execute("INSERT INTO t VALUES (?1)", [n])?));
    assert_eq!(insert.await.unwrap(), 1);
}

async fn rows(store: &SqliteStore) -> i64 {
    let count =
        |conn: &Connection| Ok(conn.query_row("SELECT count(*) FROM t", [], |row| row.get(0))?);
    store.read(count).await.unwrap()
}

/// Settings whose database, key, upload directory and blob directory are
/// all in `dir`.
fn config(dir: &Path) -> Config {
    let db = dir.join("flare.db").display().to_string();
    let key = dir.join("cell.key").display().to_string();
    let uploads = dir.join("uploads").display().to_string();
    let blobs = format!("file://{}", dir.join("blobs").display());
    let config = Config::from_lookup(|name| match name {
        "FLARE_DB" => Some(db.clone()),
        "FLARE_CELL_KEY" => Some(key.clone()),
        "FLARE_UPLOAD_DIR" => Some(uploads.clone()),
        "FLARE_BLOBS" => Some(blobs.clone()),
        _ => None,
    });
    config.unwrap()
}

fn open(dir: &Path) -> Result<AppState, StartError> {
    AppState::open(config(dir), Clock::system())
}

#[tokio::test(flavor = "multi_thread")]
async fn opening_twice_applies_migrations_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut raw = Connection::open(dir.path().join("raw.db")).unwrap();
    assert_eq!(migrate::apply(&mut raw).unwrap(), MIGRATIONS.len());
    assert_eq!(migrate::apply(&mut raw).unwrap(), 0);

    let path = dir.path().join("flare.db");
    let first = SqliteStore::open(&path).unwrap();
    assert!(first.was_new());
    let create = first.write(|tx| Ok(tx.execute_batch("CREATE TABLE t (n INTEGER)")?));
    create.await.unwrap();
    insert(&first, 7).await;
    drop(first);

    let second = SqliteStore::open(&path).unwrap();
    assert!(!second.was_new());
    assert_eq!(second.schema_version().await.unwrap(), MIGRATIONS.len());
    assert_eq!(rows(&second).await, 1);
}

#[test]
fn the_mailbox_layout_change_keeps_every_item() {
    type Item = (i64, i64, String, Option<String>, Vec<u8>, i64);
    let dir = tempfile::tempdir().unwrap();
    let mut raw = Connection::open(dir.path().join("raw.db")).unwrap();
    // As the program before 0008 left it, with items in two mailboxes. No
    // device owns them, which the copy does not ask about.
    raw.pragma_update(None, "foreign_keys", false).unwrap();
    for (_name, sql) in &MIGRATIONS[..7] {
        raw.execute_batch(sql).unwrap();
    }
    raw.pragma_update(None, "user_version", 7).unwrap();
    let group = Some("group@cell.test".to_owned());
    let items: Vec<Item> = vec![
        (1, 1, "message".to_owned(), group.clone(), vec![2; 5000], 10),
        (1, 2, "commit".to_owned(), group, Vec::new(), 30),
        (2, 1, "welcome".to_owned(), None, vec![1; 3], 20),
    ];
    for item in &items {
        let (mailbox_id, seq, kind, group_id, ciphertext, at) = item;
        let sql = "INSERT INTO mailbox_items VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
        let row = rusqlite::params![mailbox_id, seq, kind, group_id, ciphertext, at];
        raw.execute(sql, row).unwrap();
    }

    assert_eq!(migrate::apply(&mut raw).unwrap(), MIGRATIONS.len() - 7);
    let sql = "SELECT mailbox_id, seq, kind, group_id, ciphertext, enqueued_at \
               FROM mailbox_items ORDER BY mailbox_id, seq";
    let mut select = raw.prepare(sql).unwrap();
    let item = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Item> {
        let (a, b, c) = (row.get(0)?, row.get(1)?, row.get(2)?);
        Ok((a, b, c, row.get(3)?, row.get(4)?, row.get(5)?))
    };
    let kept: Vec<Item> = select
        .query_map([], item)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(kept, items);
    // The table has its rowid again, and the sweeper its index.
    let made = |name: &str| -> String {
        let sql = "SELECT sql FROM sqlite_master WHERE name = ?1";
        raw.query_row(sql, [name], |row| row.get(0)).unwrap()
    };
    assert!(!made("mailbox_items").contains("WITHOUT ROWID"));
    assert!(made("mailbox_items_by_age").contains("enqueued_at"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_newer_database_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("flare.db");
    let mut raw = Connection::open(&path).unwrap();
    let newer = i64::try_from(MIGRATIONS.len()).unwrap() + 1;
    raw.pragma_update(None, "user_version", newer).unwrap();
    assert!(matches!(
        migrate::apply(&mut raw),
        Err(StoreError::Migration(_))
    ));
    drop(raw);
    assert!(matches!(
        SqliteStore::open(&path),
        Err(StoreError::Migration(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_closure_rolls_back() {
    let (_dir, store) = scratch().await;
    let refused: Result<(), StoreError> = store
        .write(|tx| {
            tx.execute("INSERT INTO t VALUES (1)", [])?;
            Err(StoreError::Conflict)
        })
        .await;
    assert!(matches!(refused, Err(StoreError::Conflict)));
    assert_eq!(rows(&store).await, 0);
    // The writer is usable again: the refused transaction is gone.
    insert(&store, 2).await;
    assert_eq!(rows(&store).await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_committed_write_is_visible_to_every_reader() {
    let (_dir, store) = scratch().await;
    insert(&store, 1).await;
    // One more read than there are readers, so each is asked at least once.
    for _ in 0..5 {
        assert_eq!(rows(&store).await, 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_writers_serialise() {
    let (_dir, store) = scratch().await;
    insert(&store, 0).await;
    let add_one = |store: SqliteStore| async move {
        let step = store.write(|tx| {
            let n: i64 = tx.query_row("SELECT n FROM t", [], |row| row.get(0))?;
            std::thread::sleep(Duration::from_millis(2));
            Ok(tx.execute("UPDATE t SET n = ?1", [n + 1])?)
        });
        step.await
    };
    let writers: Vec<_> = (0..20)
        .map(|_| tokio::spawn(add_one(store.clone())))
        .collect();
    for writer in writers {
        assert_eq!(writer.await.unwrap().unwrap(), 1);
    }
    let total = |conn: &Connection| Ok(conn.query_row("SELECT n FROM t", [], |row| row.get(0))?);
    let total: i64 = store.read(total).await.unwrap();
    assert_eq!(total, 20);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_cannot_write() {
    let (_dir, store) = scratch().await;
    let write = store.read(|conn| Ok(conn.execute("INSERT INTO t VALUES (1)", [])?));
    assert!(matches!(write.await, Err(StoreError::Db(_))));
    assert_eq!(rows(&store).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn wal_and_foreign_keys_are_on() {
    let (_dir, store) = scratch().await;
    let pragmas = store.write(|tx| {
        let journal: String = tx.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        let foreign_keys: i64 = tx.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
        Ok((journal, foreign_keys))
    });
    assert_eq!(pragmas.await.unwrap(), ("wal".to_owned(), 1));
}

#[test]
fn new_database_creates_a_key() {
    let dir = tempfile::tempdir().unwrap();
    assert!(open(dir.path()).is_ok());
    assert_eq!(
        std::fs::read(dir.path().join("cell.key")).unwrap().len(),
        32
    );
}

#[test]
fn existing_database_without_its_key_refuses_to_start() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("cell.key");
    drop(open(dir.path()).unwrap());
    std::fs::remove_file(&key).unwrap();

    let Err(error) = open(dir.path()) else {
        panic!("a database started without its cell key");
    };
    let missing_key = matches!(
        error,
        StartError::Config(ConfigError::MissingCellKey { .. })
    );
    assert!(missing_key);
    let text = error.to_string();
    assert!(text.contains(&dir.path().join("flare.db").display().to_string()));
    assert!(text.contains(&key.display().to_string()));
    assert!(!key.exists());
}

#[test]
fn existing_database_with_its_key_starts() {
    let dir = tempfile::tempdir().unwrap();
    let before = open(dir.path()).unwrap().cell_key.public_key_b64();
    let after = open(dir.path()).unwrap().cell_key.public_key_b64();
    assert_eq!(before, after);
}

#[test]
fn a_new_database_is_its_owners_alone() {
    let dir = tempfile::tempdir().unwrap();
    // Held open, so the files SQLite keeps beside the database are there.
    let _state = open(dir.path()).unwrap();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let entry = entry.unwrap();
        let found = entry.metadata().unwrap();
        // A file is its owner's to read and write; a directory, to enter.
        let private = if found.is_dir() { 0o700 } else { 0o600 };
        assert_eq!(
            found.permissions().mode() & 0o777,
            private,
            "{:?}",
            entry.file_name()
        );
        files.push(entry.file_name().into_string().unwrap());
    }
    files.sort();
    let expected = [
        "blobs",
        "cell.key",
        "flare-vrf.key",
        "flare.db",
        "flare.db-shm",
        "flare.db-wal",
        "uploads",
    ];
    assert_eq!(files, expected);
}

#[test]
fn a_database_beside_another_cells_key_refuses_to_start() {
    let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    drop(open(dir.path()).unwrap());
    drop(open(other.path()).unwrap());
    // A restore that mixed two cells up: this one's database, that one's key.
    let key = dir.path().join("cell.key");
    std::fs::copy(other.path().join("cell.key"), &key).unwrap();

    let Err(error) = open(dir.path()) else {
        panic!("a database started beside another cell's key");
    };
    let wrong_key = matches!(error, StartError::Config(ConfigError::WrongCellKey { .. }));
    assert!(wrong_key);
    let text = error.to_string();
    assert!(text.contains(&dir.path().join("flare.db").display().to_string()));
    assert!(text.contains(&key.display().to_string()));
}

#[test]
fn a_database_made_before_keys_were_recorded_takes_the_key_beside_it() {
    // As an older program left it: the first six migrations and no more,
    // with a key beside it. Made from the migrations themselves, so the
    // ones that come after 0007 run on it once, as they would for real.
    let (dir, donor) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let key = dir.path().join("cell.key");
    let made = open(donor.path()).unwrap().cell_key.public_key_b64();
    std::fs::copy(donor.path().join("cell.key"), &key).unwrap();
    let raw = Connection::open(dir.path().join("flare.db")).unwrap();
    for (_name, sql) in &MIGRATIONS[..6] {
        raw.execute_batch(sql).unwrap();
    }
    raw.pragma_update(None, "user_version", 6).unwrap();
    drop(raw);

    let taken = open(dir.path()).unwrap().cell_key.public_key_b64();
    assert_eq!(taken, made);
    // From then on it is recorded.
    let other = tempfile::tempdir().unwrap();
    drop(open(other.path()).unwrap());
    std::fs::copy(other.path().join("cell.key"), &key).unwrap();
    let wrong_key = matches!(
        open(dir.path()),
        Err(StartError::Config(ConfigError::WrongCellKey { .. }))
    );
    assert!(wrong_key);
}

#[test]
fn a_key_that_cannot_be_written_leaves_no_database() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("flare.db").display().to_string();
    let key = dir.path().join("missing").join("cell.key");
    let settings = || {
        let key = key.display().to_string();
        Config::from_lookup(|name| match name {
            "FLARE_DB" => Some(db.clone()),
            "FLARE_CELL_KEY" => Some(key.clone()),
            "FLARE_UPLOAD_DIR" => Some(dir.path().join("uploads").display().to_string()),
            "FLARE_BLOBS" => Some(format!("file://{}", dir.path().join("blobs").display())),
            _ => None,
        })
    };

    let Err(error) = AppState::open(settings().unwrap(), Clock::system()) else {
        panic!("the key's directory does not exist");
    };
    assert!(matches!(error, StartError::Io(_)));
    assert!(error.to_string().starts_with("FLARE_CELL_KEY: "));
    // Nothing is left that would refuse the next start for want of a key.
    assert!(!dir.path().join("flare.db").exists());

    std::fs::create_dir(dir.path().join("missing")).unwrap();
    assert!(AppState::open(settings().unwrap(), Clock::system()).is_ok());
}
