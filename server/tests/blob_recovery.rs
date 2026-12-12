//! Blob recovery and expiry (docs/guidelines/delivery.md D11 to D13):
//! expired uploads cannot restart; transient I/O preserves resumable work;
//! sweep locks, bounded pages, orphan cleanup and tombstone privacy.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use flare_server::address::{BlobId, UploadId};
use flare_server::blobs::{BlobBackend, BlobError, ByteStream, Owner};
use flare_server::config::{BlobLocation, Config};
use flare_server::error::ApiError;
use flare_server::refusal;
use flare_server::service::{blob_sweep, blobs};
use std::path::Path;
use std::sync::Arc;
use support::client::TestClient;
use support::group::TestGroup;
use support::{TestCell, TestResponse};

async fn setup() -> (TestCell, TestGroup, String, String) {
    let cell = TestCell::start().await;
    let group = TestGroup::create(&cell, &TestClient::new_account(&cell).await).await;
    let owner = Owner::Group(group.group_id.parse().unwrap());
    let upload = blobs::start(&cell.state, owner, 104, "test").await.unwrap();
    (cell, group, upload.upload_id, upload.blob_id)
}

fn staging(cell: &TestCell, id: &str) -> std::path::PathBuf {
    let id: UploadId = id.parse().unwrap();
    cell.state.config.upload_dir.join(id.address().local())
}

async fn patch(cell: &TestCell, id: &str, at: usize) -> TestResponse {
    let req = Request::patch(format!("/v1/uploads/{id}"))
        .header("upload-offset", at)
        .body(Body::from(vec![1; 10]))
        .unwrap();
    cell.send(req).await
}

#[tokio::test]
async fn an_expired_upload_refuses_head_and_piece_before_a_sweep() {
    let (cell, _, upload, _) = setup().await;
    cell.advance(86_400);
    let head = Request::head(format!("/v1/uploads/{upload}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(cell.send(head).await.status, StatusCode::GONE);
    assert_eq!(patch(&cell, &upload, 0).await.status, StatusCode::GONE);
}

#[tokio::test]
async fn staging_io_failure_preserves_the_upload() {
    let (cell, group, upload, blob) = setup().await;
    assert_eq!(
        patch(&cell, &upload, 0).await.status,
        StatusCode::NO_CONTENT
    );
    let path = staging(&cell, &upload);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_eq!(
        patch(&cell, &upload, 10).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        blobs::offset(&cell.state, &upload).await.unwrap(),
        (10, false)
    );
    // Restore the intact bytes: the same upload continues.
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, [1; 10]).unwrap();
    assert_eq!(
        patch(&cell, &upload, 10).await.status,
        StatusCode::NO_CONTENT
    );
    let req = Request::get(format!("/v1/blobs/{blob}"))
        .header("authorization", format!("Bearer {}", group.bearer()))
        .header("flare-group", group.group_id)
        .header("range", "bytes=0-19")
        .body(Body::empty())
        .unwrap();
    assert_eq!(cell.send(req).await.body.as_ref(), &[1; 20]);
}

#[tokio::test]
async fn a_piece_rechecks_the_free_space_floor() {
    let (cell, _, upload, _) = setup().await;
    let mut state = cell.state.clone();
    let config = Config::from_lookup(|key| match key {
        "FLARE_CELL_HOST" => Some(cell.host.clone()),
        "FLARE_UPLOAD_DIR" => Some(cell.state.config.upload_dir.display().to_string()),
        "FLARE_BLOB_MIN_FREE_BYTES" => Some(u64::MAX.to_string()),
        _ => None,
    })
    .unwrap();
    state.config = Arc::new(config);
    let result = blobs::append(&state, &upload, 0, Body::from(vec![1; 10]), "test").await;
    assert_eq!(
        result,
        Err(ApiError::Unavailable(refusal::NO_ROOM_FOR_BLOBS))
    );
    assert_eq!(
        blobs::offset(&cell.state, &upload).await.unwrap(),
        (0, false)
    );
}

#[tokio::test]
async fn the_sweep_skips_a_piece_holding_its_upload() {
    let (cell, _, upload, blob) = setup().await;
    let place = cell.state.upload_locks.take(upload.clone(), 1).unwrap();
    cell.advance(86_400);
    assert_eq!(
        blob_sweep::sweep(&cell.state, cell.clock.now())
            .await
            .unwrap(),
        0
    );
    assert!(staging(&cell, &upload).exists());
    drop(place);
    assert_eq!(
        blob_sweep::sweep(&cell.state, cell.clock.now())
            .await
            .unwrap(),
        1
    );
    assert!(!staging(&cell, &upload).exists());
    // The tombstone keeps neither metadata nor readers.
    let conn = rusqlite::Connection::open(&cell.state.config.db).unwrap();
    let cleared: bool = conn.query_row(
        "SELECT owner IS NULL AND size IS NULL AND reads IS NULL AND readers IS NULL FROM blobs WHERE blob_id = ?1",
        [&blob], |row| row.get(0)).unwrap();
    assert!(cleared);
}

struct Down;
#[async_trait]
impl BlobBackend for Down {
    async fn put_file(&self, _: &BlobId, _: &Path) -> Result<(), BlobError> {
        Err(BlobError::Provider(503))
    }
    async fn get_range(&self, _: &BlobId, _: u64, _: u64) -> Result<ByteStream, BlobError> {
        Err(BlobError::Provider(503))
    }
    async fn delete(&self, _: &BlobId) -> Result<(), BlobError> {
        Err(BlobError::Provider(503))
    }
}

#[tokio::test]
async fn backend_outage_does_not_keep_expired_staging_bytes() {
    let (cell, _, upload, blob) = setup().await;
    assert_eq!(
        patch(&cell, &upload, 0).await.status,
        StatusCode::NO_CONTENT
    );
    cell.advance(86_400);
    let mut state = cell.state.clone();
    state.blobs = Arc::new(Down);
    assert_eq!(
        blob_sweep::sweep(&state, cell.clock.now()).await.unwrap(),
        0
    );
    assert!(!staging(&cell, &upload).exists());
    assert!(
        state
            .store
            .blob_get(blob.parse().unwrap())
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn a_sweep_walks_more_than_one_page() {
    let (cell, group, _, _) = setup().await;
    let owner = Owner::Group(group.group_id.parse().unwrap());
    for _ in 0..101 {
        blobs::start(&cell.state, owner.clone(), 104, "test")
            .await
            .unwrap();
    }
    cell.advance(86_400);
    assert_eq!(
        blob_sweep::sweep(&cell.state, cell.clock.now())
            .await
            .unwrap(),
        102
    );
    assert_eq!(
        std::fs::read_dir(&cell.state.config.upload_dir)
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn startup_recovery_removes_only_unnamed_files() {
    let (cell, _, upload, blob) = setup().await;
    let BlobLocation::File(dir) = &cell.state.config.blobs else {
        panic!("file backend");
    };
    let orphan = BlobId::new(&cell.host).unwrap();
    let object = dir.join(orphan.address().local());
    let part = object.with_extension("part");
    std::fs::write(&object, [1; 104]).unwrap();
    std::fs::write(&part, [1; 20]).unwrap();
    let orphan_upload = UploadId::new(&cell.host).unwrap();
    let staged = staging(&cell, &orphan_upload.to_string());
    std::fs::write(&staged, [1; 30]).unwrap();
    let named: BlobId = blob.parse().unwrap();
    let named_part = dir.join(named.address().local()).with_extension("part");
    std::fs::write(&named_part, [1; 20]).unwrap();
    assert_eq!(blob_sweep::orphans(&cell.state).await.unwrap(), 3);
    assert!(named_part.exists());
    assert!(staging(&cell, &upload).exists());
    assert!(!object.exists() && !part.exists() && !staged.exists());
    cell.state.blobs.delete(&named).await.unwrap();
    assert!(!named_part.exists());
}

#[tokio::test]
async fn a_failed_filesystem_put_removes_its_partial_copy() {
    let (cell, _, _, blob) = setup().await;
    let BlobLocation::File(dir) = &cell.state.config.blobs else {
        panic!("file backend");
    };
    let id: BlobId = blob.parse().unwrap();
    let target = dir.join(id.address().local());
    std::fs::create_dir(&target).unwrap(); // rename cannot replace a directory
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), [7; 104]).unwrap();
    assert!(cell.state.blobs.put_file(&id, file.path()).await.is_err());
    assert!(!target.with_extension("part").exists());
}
