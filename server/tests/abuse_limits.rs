//! Limits that hold against keys that cost nothing to make
//! (docs/guidelines/delivery.md D20; ARCHITECTURE.md §8): device
//! registrations by network, groups by account, and a removed member's old
//! token cannot use up the group's commits.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::Value;
use support::client::{TestClient, b64url, post_json, random_bytes};
use support::group::TestGroup;
use support::{TestCell, TestResponse};

#[tokio::test]
async fn device_registrations_are_limited_per_network() {
    let cell = TestCell::start_limited().await;
    // Each one a new identity the cell does not know: proved, then refused,
    // and still counted for the network.
    for _ in 0..20 {
        let stranger = TestClient::generate();
        let refused = stranger
            .register(&cell, "/v1/devices", &stranger.device_body())
            .await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let stranger = TestClient::generate();
    let limited = stranger
        .register(&cell, "/v1/devices", &stranger.device_body())
        .await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn groups_are_limited_per_account() {
    let cell = TestCell::start_limited().await;
    let creator = TestClient::new_account(&cell).await;
    for _ in 0..20 {
        TestGroup::create(&cell, &creator).await;
    }
    // Another device of the same account shares the account's bucket.
    let sibling = creator.add_device(&cell).await;
    let body = serde_json::json!({
        "delivery_token_hash": b64url(&[1u8; 32]),
        "member_ref": support::key_package_ref(&random_bytes(64), &cell.host),
    });
    let limited = sibling
        .signed(&cell, axum::http::Method::POST, "/v1/groups", Some(body))
        .await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
}

/// A commit sent with `bearer`, whatever the group's current token is.
async fn commit_with(
    cell: &TestCell,
    group: &TestGroup,
    bearer: &str,
    body: &Value,
) -> TestResponse {
    let path = format!("/v1/groups/{}/commits", group.group_id);
    let mut request: Request<Body> = post_json(&path, body);
    let headers = request.headers_mut();
    let bearer = format!("Bearer {bearer}");
    headers.insert(header::AUTHORIZATION, bearer.parse().unwrap());
    let key = b64url(&random_bytes(16));
    headers.insert("idempotency-key", key.parse().unwrap());
    cell.send(request).await
}

#[tokio::test]
async fn an_old_token_cannot_use_up_the_groups_commits() {
    let cell = TestCell::start_limited().await;
    let creator = TestClient::new_account(&cell).await;
    let mut group = TestGroup::create(&cell, &creator).await;
    // What a member removed at this commit still holds.
    let (stale, old) = (group.clone(), group.bearer());
    assert_eq!(
        group.commit(&cell, Vec::new(), &[]).await.status,
        StatusCode::OK
    );
    let (body, _) = stale.commit_body(Vec::new(), &[]);
    let mut statuses = Vec::new();
    for _ in 0..21 {
        statuses.push(commit_with(&cell, &stale, &old, &body).await.status);
    }
    assert_eq!(statuses[0], StatusCode::CONFLICT);
    assert_eq!(statuses[20], StatusCode::TOO_MANY_REQUESTS);
    // The members' own commits still go through.
    assert_eq!(
        group.commit(&cell, Vec::new(), &[]).await.status,
        StatusCode::OK
    );
}
