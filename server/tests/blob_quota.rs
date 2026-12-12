//! What a group may hold in blobs, and the operator's end of them
//! (docs/guidelines/delivery.md D12, D13; ARCHITECTURE.md §7): a group's
//! blobs not yet ended hold at most `FLARE_GROUP_BLOB_BYTES` by their
//! declared sizes, past which a start is 429 `group_blob_quota` with the
//! wait for its oldest one to end; `flare-server blobs end <group_id>`
//! ends them all on a cell's database with no server running.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::process::Command;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use flare_server::service::blobs::UPLOAD_SECS;
use support::client::TestClient;
use support::group::TestGroup;
use support::server::db;
use support::{START, TestCell, TestResponse};

/// A Padmé length, and a cell whose groups may hold two blobs of it.
const LENGTH: u64 = 104;

async fn quota_cell() -> TestCell {
    let settings = [
        ("FLARE_MAX_BLOB_BYTES", LENGTH.to_string()),
        ("FLARE_GROUP_BLOB_BYTES", (2 * LENGTH).to_string()),
    ];
    TestCell::start_with_settings("cell.test", &settings).await
}

async fn group(cell: &TestCell) -> TestGroup {
    TestGroup::create(cell, &TestClient::new_account(cell).await).await
}

async fn start(cell: &TestCell, group: &TestGroup) -> TestResponse {
    let request = Request::post("/v1/blobs")
        .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
        .header("flare-group", &group.group_id)
        .header("upload-length", LENGTH)
        .header("upload-complete", "?0");
    cell.send(request.body(Body::empty()).unwrap()).await
}

#[tokio::test]
async fn a_group_past_its_blob_bytes_waits_for_its_oldest_blob_to_end() {
    let cell = quota_cell().await;
    let full = group(&cell).await;
    for _ in 0..2 {
        assert_eq!(start(&cell, &full).await.status, StatusCode::CREATED);
    }
    cell.advance(600);
    let refused = start(&cell, &full).await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused.json()["code"], "group_blob_quota");
    let wait = (UPLOAD_SECS - 600).to_string();
    assert_eq!(refused.headers[header::RETRY_AFTER], wait.as_str());
    // Another group holds its own.
    let other = group(&cell).await;
    assert_eq!(start(&cell, &other).await.status, StatusCode::CREATED);
    // Once the oldest ended, it counts no more.
    cell.advance(UPLOAD_SECS - 600);
    assert_eq!(start(&cell, &full).await.status, StatusCode::CREATED);
}

/// `flare-server blobs end <group_id>` against `cell`'s files.
fn blobs_end(cell: &TestCell, group_id: &str) -> std::process::Output {
    let config = &cell.state.config;
    let blobs = match &config.blobs {
        flare_server::config::BlobLocation::File(path) => format!("file://{}", path.display()),
        flare_server::config::BlobLocation::S3 { .. } => unreachable!("a test cell keeps files"),
    };
    Command::new(env!("CARGO_BIN_EXE_flare-server"))
        .env_clear()
        .env("FLARE_CELL_HOST", &config.cell_host)
        .env("FLARE_DB", &config.db)
        .env("FLARE_CELL_KEY", &config.cell_key)
        .env("FLARE_UPLOAD_DIR", &config.upload_dir)
        .env("FLARE_BLOBS", blobs)
        .args(["blobs", "end", group_id])
        .output()
        .unwrap()
}

#[tokio::test]
async fn the_operator_ends_a_groups_blobs_with_no_server_running() {
    let cell = quota_cell().await;
    // The command reads the machine's clock: the cell's is moved to it.
    let real = time::OffsetDateTime::now_utc().unix_timestamp();
    cell.advance(real - START);
    let full = group(&cell).await;
    for _ in 0..2 {
        assert_eq!(start(&cell, &full).await.status, StatusCode::CREATED);
    }
    let other = group(&cell).await;
    assert_eq!(start(&cell, &other).await.status, StatusCode::CREATED);
    let ended = blobs_end(&cell, &full.group_id);
    assert!(ended.status.success(), "{ended:?}");
    assert_eq!(String::from_utf8(ended.stdout).unwrap().trim(), "2");
    // Ended now: none of the group's is counted, the other group's is.
    let sql = "SELECT COUNT(*) FROM blobs WHERE owner = ?1 AND expires_at > ?2";
    let live = |group: &TestGroup| -> i64 {
        let owner = format!("group:{}", group.group_id);
        let now = cell.clock.unix() + 60;
        db(&cell)
            .query_row(sql, rusqlite::params![owner, now], |row| row.get(0))
            .unwrap()
    };
    assert_eq!((live(&full), live(&other)), (0, 1));
    cell.advance(120);
    assert_eq!(start(&cell, &full).await.status, StatusCode::CREATED);
    let again = blobs_end(&cell, "not a group");
    assert_eq!(again.status.code(), Some(2));
}
