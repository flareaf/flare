//! How long a key package is handed out (docs/guidelines/keys.md K12): an
//! ordinary one for 56 days after its upload, counted on the cell's clock,
//! and the last resort whatever its age. The upload says how many wait.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::{Method, StatusCode};
use flare_server::sweeper;
use serde_json::{Value, json};
use support::client::{TestClient, b64url, random_bytes};
use support::{TestCell, TestResponse};

const DAY: i64 = 86_400;

/// Uploads `body` as `client`'s key packages.
async fn upload(cell: &TestCell, client: &TestClient, body: Value) -> TestResponse {
    let path = format!("/v1/devices/{}/key-packages", client.id());
    client.signed(cell, Method::PUT, &path, Some(body)).await
}

/// Uploads these packages and returns how many the cell says wait.
async fn waiting(cell: &TestCell, client: &TestClient, packages: &[&Vec<u8>]) -> u64 {
    let texts: Vec<String> = packages.iter().map(|bytes| b64url(bytes)).collect();
    let response = upload(cell, client, json!({"key_packages": texts})).await;
    assert_eq!(response.status, StatusCode::OK);
    response.json()["waiting"].as_u64().unwrap()
}

/// The key packages one claim of `client`'s account hands out.
async fn claim(cell: &TestCell, client: &TestClient) -> Vec<Vec<u8>> {
    let token = client.invite(cell).await;
    cell.claim(&token).await.key_packages().unwrap()
}

/// How many rows one sweep's `key_packages` job deleted.
async fn sweep(cell: &TestCell) -> u64 {
    let results = sweeper::run_once(&cell.state).await;
    let found = results.into_iter().find(|(job, _)| *job == "key_packages");
    found.unwrap().1.unwrap()
}

#[tokio::test]
async fn the_upload_answers_how_many_wait() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let [a, b, c] = [(); 3].map(|()| random_bytes(64));
    assert_eq!(waiting(&cell, &client, &[&a]).await, 1);
    assert_eq!(waiting(&cell, &client, &[&b, &c]).await, 3);
    // A claimed one no longer waits; a last resort never counts.
    claim(&cell, &client).await;
    let body = json!({"key_packages": [], "last_resort": b64url(&random_bytes(64))});
    let response = upload(&cell, &client, body).await;
    assert_eq!(response.json(), json!({"waiting": 2}));
}

#[tokio::test]
async fn a_package_56_days_old_is_not_handed_out() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let [first, second, fresh] = [(); 3].map(|()| random_bytes(64));
    waiting(&cell, &client, &[&first, &second]).await;
    cell.advance(DAY);
    waiting(&cell, &client, &[&fresh]).await;
    // A second short of 56 days after their upload the oldest still go
    // first; at 56 days they are stale, and the next one goes instead.
    cell.advance(55 * DAY - 1);
    assert_eq!(claim(&cell, &client).await, [first]);
    cell.advance(1);
    assert_eq!(claim(&cell, &client).await, [fresh]);
    assert_eq!(claim(&cell, &client).await, Vec::<Vec<u8>>::new());
}

#[tokio::test]
async fn the_sweeper_deletes_a_stale_package() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    waiting(&cell, &client, &[&random_bytes(64)]).await;
    cell.advance(56 * DAY - 1);
    assert_eq!(sweep(&cell).await, 0);
    cell.advance(1);
    assert_eq!(sweep(&cell).await, 1);
    assert_eq!(sweep(&cell).await, 0);
}

#[tokio::test]
async fn a_stale_last_resort_is_still_handed_out() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let last = random_bytes(64);
    let body = json!({"key_packages": [], "last_resort": b64url(&last)});
    assert_eq!(upload(&cell, &client, body).await.status, StatusCode::OK);
    cell.advance(100 * DAY);
    assert_eq!(sweep(&cell).await, 0);
    assert_eq!(claim(&cell, &client).await, [last]);
}

#[tokio::test]
async fn the_same_bytes_uploaded_again_keep_their_age() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let package = random_bytes(64);
    assert_eq!(waiting(&cell, &client, &[&package]).await, 1);
    cell.advance(30 * DAY);
    assert_eq!(waiting(&cell, &client, &[&package]).await, 1);
    // Fresh again only if the upload counted, which it must not: the
    // package's own lifetime started when it was made.
    cell.advance(26 * DAY);
    assert_eq!(waiting(&cell, &client, &[&package]).await, 0);
    assert_eq!(claim(&cell, &client).await, Vec::<Vec<u8>>::new());
}

#[tokio::test]
async fn only_fresh_packages_count_against_the_most_waiting() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    for _ in 0..5 {
        client.publish_key_packages(&cell, 100).await;
    }
    let one = || json!({"key_packages": [b64url(&random_bytes(64))]});
    assert_eq!(
        upload(&cell, &client, one()).await.status,
        StatusCode::CONFLICT
    );
    cell.advance(56 * DAY);
    let response = upload(&cell, &client, one()).await;
    assert_eq!(response.json(), json!({"waiting": 1}));
}
