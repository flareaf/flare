//! Retries and mistakes around a commit (docs/guidelines/delivery.md D16,
//! D17): a send delivered before a commit is not delivered twice, another
//! commit under a used key is not told it won, and a wrong epoch is the
//! client's mistake, not a race.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use support::client::{TestClient, b64url, random_bytes};
use support::group::{TestGroup, kinds, mailbox};
use support::{TestCell, TestResponse};

/// A message sent with `bearer` under `key`.
async fn send(cell: &TestCell, group: &TestGroup, bearer: &str, key: &str) -> TestResponse {
    let path = format!("/v1/groups/{}/messages", group.group_id);
    let request = Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .header("idempotency-key", key);
    cell.send(request.body(Body::from("message")).unwrap())
        .await
}

#[tokio::test]
async fn a_send_delivered_before_a_commit_is_answered_202_after_it() {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let mut group = TestGroup::create(&cell, &creator).await;
    let old = group.bearer();
    assert_eq!(
        send(&cell, &group, &old, "k1").await.status,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        group.commit(&cell, Vec::new(), &[]).await.status,
        StatusCode::OK
    );
    // Its answer was lost: the retry with the old token is told it was
    // delivered, and nothing is queued again.
    assert_eq!(
        send(&cell, &group, &old, "k1").await.status,
        StatusCode::ACCEPTED
    );
    // A send never delivered is sent again with the new token.
    assert_eq!(
        send(&cell, &group, &old, "k2").await.status,
        StatusCode::CONFLICT
    );
    assert_eq!(
        kinds(&mailbox(&cell, &creator).await),
        ["message", "commit"]
    );
}

#[tokio::test]
async fn another_commit_under_a_used_key_is_not_told_it_won() {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let group = TestGroup::create(&cell, &creator).await;
    let (first, _) = group.commit_body(Vec::new(), &[]);
    let (second, _) = group.commit_body(Vec::new(), &[]);
    let won = cell.send(group.commit_request("same", &first)).await;
    assert_eq!(won.status, StatusCode::OK);
    // Same key, other bytes, the token now one epoch old: a loser.
    let lost = cell.send(group.commit_request("same", &second)).await;
    assert_eq!(lost.status, StatusCode::CONFLICT);
    // The winner's own retry is still answered as it was.
    let again = cell.send(group.commit_request("same", &first)).await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(again.body, won.body);
}

#[tokio::test]
async fn a_wrong_epoch_with_the_current_token_is_422() {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let group = TestGroup::create(&cell, &creator).await;
    let (mut body, _) = group.commit_body(Vec::new(), &[]);
    body["epoch"] = 5.into();
    let key = b64url(&random_bytes(16));
    let refused = cell.send(group.commit_request(&key, &body)).await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(refused.json()["detail"], "epoch");
}
