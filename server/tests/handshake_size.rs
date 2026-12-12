//! How big a commit, a Welcome and a message may be
//! (docs/guidelines/delivery.md D21): a commit and each Welcome 1 MiB, a
//! message 256 KiB, as the defaults set them.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::json;
use support::client::{TestClient, b64url, random_bytes};
use support::group::{TestGroup, claimed_refs, mailbox, welcome};
use support::{TestCell, TestResponse};

const KIB: usize = 1024;

/// A cell, an account's device on it, and a group that device opened.
async fn group_of_one() -> (TestCell, TestClient, TestGroup) {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let group = TestGroup::create(&cell, &creator).await;
    (cell, creator, group)
}

/// A commit with `len` bytes of commit and no welcome.
async fn commit_of(cell: &TestCell, group: &TestGroup, len: usize) -> TestResponse {
    let (mut body, _) = group.commit_body(Vec::new(), &[]);
    body["commit"] = json!(b64url(&random_bytes(len)));
    cell.send(group.commit_request("big", &body)).await
}

#[tokio::test]
async fn a_commit_of_300_kib_is_taken() {
    let (cell, _, group) = group_of_one().await;
    let response = commit_of(&cell, &group, 300 * KIB).await;
    assert_eq!(response.status, StatusCode::OK);
}

#[tokio::test]
async fn a_welcome_of_300_kib_reaches_its_member() {
    let (cell, _, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    let refs = claimed_refs(&cell, &member).await;
    let bytes = random_bytes(300 * KIB);
    let response = group.commit(&cell, vec![welcome(&refs, &bytes)], &[]).await;
    assert_eq!(response.status, StatusCode::OK);
    let lines = mailbox(&cell, &member).await;
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["kind"], "welcome");
    assert_eq!(lines[0]["ciphertext"], b64url(&bytes));
}

#[tokio::test]
async fn a_commit_over_1_mib_is_413() {
    let (cell, _, group) = group_of_one().await;
    let response = commit_of(&cell, &group, 1024 * KIB + 1).await;
    assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(response.json()["detail"], "commit");
    // At the limit it is taken.
    let response = commit_of(&cell, &group, 1024 * KIB).await;
    assert_eq!(response.status, StatusCode::OK);
}

#[tokio::test]
async fn a_message_over_256_kib_is_still_413() {
    let (cell, _, group) = group_of_one().await;
    let send = |len: usize| {
        let path = format!("/v1/groups/{}/messages", group.group_id);
        let request = Request::post(path)
            .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
            .header(header::CONTENT_TYPE, "message/mls")
            .header("idempotency-key", b64url(&random_bytes(16)));
        request.body(Body::from(random_bytes(len))).unwrap()
    };
    let over = cell.send(send(256 * KIB + 1)).await;
    assert_eq!(over.status, StatusCode::PAYLOAD_TOO_LARGE);
    let most = cell.send(send(256 * KIB)).await;
    assert_eq!(most.status, StatusCode::ACCEPTED);
}
