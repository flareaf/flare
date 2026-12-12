//! Claimed key packages (docs/guidelines/delivery.md D3; docs/guidelines/
//! keys.md K12; ARCHITECTURE.md D4): the row a welcome names is deleted 30
//! days after the claim, a package nobody claimed 56 days after its upload,
//! and a last-resort package stays.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::{Method, StatusCode};
use flare_server::sweeper;
use serde_json::{Value, json};
use support::TestCell;
use support::client::{TestClient, b64url, random_bytes};

const DAY: i64 = 86_400;

/// How many rows one sweep's `key_packages` job deleted.
async fn sweep(cell: &TestCell) -> u64 {
    let results = sweeper::run_once(&cell.state).await;
    let found = results.into_iter().find(|(job, _)| *job == "key_packages");
    found.unwrap().1.unwrap()
}

/// The key packages a claim with `token` hands out.
async fn claim(cell: &TestCell, token: &str) -> Result<Vec<Vec<u8>>, StatusCode> {
    cell.claim(token).await.key_packages()
}

/// What `client` is told when it uploads `body` as its key packages.
async fn publish(cell: &TestCell, client: &TestClient, body: Value) -> StatusCode {
    let path = format!("/v1/devices/{}/key-packages", client.id());
    let response = client.signed(cell, Method::PUT, &path, Some(body)).await;
    response.status
}

#[tokio::test]
async fn a_claimed_row_is_deleted_thirty_days_after_its_claim() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let packages = client.publish_key_packages(&cell, 2).await;
    let token = client.invite(&cell).await;
    assert_eq!(claim(&cell, &token).await, Ok(vec![packages[0].clone()]));
    cell.advance(DAY);
    assert_eq!(claim(&cell, &token).await, Ok(vec![packages[1].clone()]));

    // One second short of thirty days after the first claim.
    cell.advance(29 * DAY - 1);
    assert_eq!(sweep(&cell).await, 0);
    cell.advance(1);
    assert_eq!(sweep(&cell).await, 1);
    assert_eq!(sweep(&cell).await, 0);
    // The second was claimed a day later, and goes a day later.
    cell.advance(DAY - 1);
    assert_eq!(sweep(&cell).await, 0);
    cell.advance(1);
    assert_eq!(sweep(&cell).await, 1);
}

#[tokio::test]
async fn a_last_resort_package_stays_however_old() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let [first, second, last] = [(); 3].map(|()| random_bytes(64));
    let body = json!({
        "key_packages": [b64url(&first), b64url(&second)],
        "last_resort": b64url(&last),
    });
    assert_eq!(publish(&cell, &client, body).await, StatusCode::OK);
    let token = client.invite(&cell).await;
    assert_eq!(claim(&cell, &token).await, Ok(vec![first]));

    cell.advance(400 * DAY);
    // The claimed row, and the one nobody claimed, which is stale (K12).
    assert_eq!(sweep(&cell).await, 2);
    // The last resort is handed out as often as it is asked for.
    for _ in 0..2 {
        assert_eq!(claim(&cell, &token).await, Ok(vec![last.clone()]));
    }
    cell.advance(400 * DAY);
    // The two claims of the last resort a welcome could have used (K11);
    // the package itself stays.
    assert_eq!(sweep(&cell).await, 2);
    assert_eq!(claim(&cell, &token).await, Ok(vec![last]));
}

#[tokio::test]
async fn a_deleted_row_is_gone_and_not_only_counted() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let package = random_bytes(64);
    let body = || json!({"key_packages": [b64url(&package)]});
    assert_eq!(publish(&cell, &client, body()).await, StatusCode::OK);
    let token = client.invite(&cell).await;
    assert_eq!(claim(&cell, &token).await, Ok(vec![package.clone()]));
    // The claimed row is still there: the same bytes are a package the
    // cell knows, and it is not handed out twice.
    assert_eq!(publish(&cell, &client, body()).await, StatusCode::OK);
    assert_eq!(claim(&cell, &token).await, Ok(Vec::new()));

    cell.advance(30 * DAY);
    assert_eq!(sweep(&cell).await, 1);
    // The reference is unknown again: the same bytes are a new package.
    assert_eq!(publish(&cell, &client, body()).await, StatusCode::OK);
    assert_eq!(claim(&cell, &token).await, Ok(vec![package]));
}
