//! Migration 0030 on a cell that kept backups (docs/guidelines/delivery.md
//! D11–D13; ARCHITECTURE.md §7): the `backups` table goes, and every blob a
//! backup owned ends at once, as `end_owner` ends an owner's blobs, so the
//! next blob sweep removes its bytes, staged or stored, and its rows. A
//! group's blobs are left as they were.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::path::PathBuf;

use flare_server::address::{BlobId, GroupId, UploadId};
use flare_server::cell_key::CellKey;
use flare_server::config::BlobLocation;
use flare_server::service::blob_sweep;
use flare_server::store::migrate::{self, MIGRATIONS};
use rusqlite::{Connection, OptionalExtension, params};
use support::TestCell;
use time::OffsetDateTime;

/// The schema just before 0030.
const BEFORE: usize = 29;

struct Row {
    state: String,
    owner: Option<String>,
    expires_at: Option<i64>,
}

fn row(conn: &Connection, blob: &BlobId) -> Row {
    let sql = "SELECT state, owner, expires_at FROM blobs WHERE blob_id = ?1";
    conn.query_row(sql, [blob.to_string()], |row| {
        Ok(Row {
            state: row.get(0)?,
            owner: row.get(1)?,
            expires_at: row.get(2)?,
        })
    })
    .unwrap()
}

fn stored(cell: &TestCell, blob: &BlobId) -> PathBuf {
    let BlobLocation::File(dir) = &cell.state.config.blobs else {
        panic!("a test cell keeps its blobs in files");
    };
    dir.join(blob.address().local())
}

fn insert(conn: &Connection, blob: &BlobId, state: &str, owner: &str, expires_at: Option<i64>) {
    conn.execute(
        "INSERT INTO blobs (blob_id, size, state, owner, expires_at) \
         VALUES (?1, 1024, ?2, ?3, ?4)",
        params![blob.to_string(), state, owner, expires_at],
    )
    .unwrap();
}

#[tokio::test]
async fn backups_and_their_bytes_go_and_a_group_keeps_its_own() {
    assert_eq!(MIGRATIONS[BEFORE].0, "0030_drop_backups");
    let host = "cell.test";
    // The database as a cell left it before 0030: migrations 1 to 29.
    let fixture = tempfile::tempdir().unwrap();
    let db = fixture.path().join("flare.db");
    let conn = Connection::open(&db).unwrap();
    for (number, (_name, sql)) in (1i64..).zip(&MIGRATIONS[..BEFORE]) {
        conn.execute_batch(sql).unwrap();
        conn.pragma_update(None, "user_version", number).unwrap();
    }
    let now = OffsetDateTime::now_utc().unix_timestamp();

    let backup_id = "q0Z9-x_3".repeat(5) + "abc";
    let owner = format!("backup:{backup_id}");
    let group = format!("group:{}", GroupId::new(host).unwrap());
    let manifest = BlobId::new(host).unwrap();
    let piece = BlobId::new(host).unwrap();
    let upload = UploadId::new(host).unwrap();
    let interrupted = BlobId::new(host).unwrap();
    let photo = BlobId::new(host).unwrap();
    conn.execute(
        "INSERT INTO backups (backup_id, public_key, manifest_blob, updated_at) \
         VALUES (?1, ?2, ?3, ?4)",
        params![backup_id, [8u8; 32].as_slice(), manifest.to_string(), now],
    )
    .unwrap();
    insert(&conn, &manifest, "complete", &owner, None);
    insert(&conn, &piece, "uploading", &owner, Some(now + 86_400));
    conn.execute(
        "INSERT INTO uploads (upload_id, blob_id, length, offset) VALUES (?1, ?2, 1024, 512)",
        params![upload.to_string(), piece.to_string()],
    )
    .unwrap();
    // A sweep that stopped after the end came but before the bytes went.
    insert(&conn, &interrupted, "complete", &owner, Some(now - 100));
    insert(&conn, &photo, "complete", &group, None);
    drop(conn);

    // The cell opens it through the normal path, applying 0030 and after.
    // Its key, made when that cell first started.
    let key = fixture.path().join("cell.key");
    CellKey::load_or_create(&key).unwrap();
    let files = [
        ("FLARE_DB", db.display().to_string()),
        ("FLARE_CELL_KEY", key.display().to_string()),
    ];
    let cell = TestCell::start_with_settings(host, &files).await;
    let conn = Connection::open(&db).unwrap();
    assert_eq!(migrate::version(&conn).unwrap(), MIGRATIONS.len());
    let staged = cell.state.config.upload_dir.join(upload.address().local());
    std::fs::write(&staged, [1u8; 512]).unwrap();
    for blob in [&manifest, &interrupted, &photo] {
        std::fs::write(stored(&cell, blob), [2u8; 1024]).unwrap();
    }

    let table: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE name IN ('backups', 'backups_by_update')",
            [],
            |row| row.get(0),
        )
        .optional()
        .unwrap();
    assert_eq!(table, None);
    for blob in [&manifest, &piece] {
        let ended = row(&conn, blob).expires_at.unwrap();
        assert!((now..now + 60).contains(&ended), "ends at {ended}");
    }
    assert_eq!(row(&conn, &interrupted).expires_at, Some(now - 100));

    let later = OffsetDateTime::from_unix_timestamp(now + 60).unwrap();
    assert_eq!(blob_sweep::sweep(&cell.state, later).await.unwrap(), 3);

    for blob in [&manifest, &piece, &interrupted] {
        let gone = row(&conn, blob);
        assert_eq!((gone.state.as_str(), gone.owner), ("gone", None));
        assert!(!stored(&cell, blob).exists());
    }
    assert!(!staged.exists());
    let uploads: i64 = conn
        .query_row("SELECT count(*) FROM uploads", [], |row| row.get(0))
        .unwrap();
    assert_eq!(uploads, 0);
    let kept = row(&conn, &photo);
    assert_eq!(
        (kept.state.as_str(), kept.owner, kept.expires_at),
        ("complete", Some(group), None)
    );
    assert!(stored(&cell, &photo).exists());
}
