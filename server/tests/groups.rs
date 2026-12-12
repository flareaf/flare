//! Delivery groups on a cell (docs/guidelines/delivery.md D5, D15, D16,
//! D17; ARCHITECTURE.md D14): who opens one, that one commit ends an
//! epoch, which epoch a token is for, and that a retry changes nothing.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::task::Poll;

use axum::http::{Method, StatusCode, header};
use flare_server::address::GroupId;
use flare_server::api::delivery::groups::Commit;
use flare_server::auth::extract::{GroupToken, TokenEpoch};
use flare_server::service;
use serde_json::json;
use support::client::{TestClient, b64url, random_bytes};
use support::group::{TestGroup, claimed_refs, kinds, mailbox, welcome};
use support::stream::{next_line, no_line_within, queue, stream};
use support::{TestCell, TestResponse, key_package_ref};

const GROUPS: &str = "/v1/groups";

/// A cell, an account's device on it, and a group that device opened.
async fn group_of_one() -> (TestCell, TestClient, TestGroup) {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let group = TestGroup::create(&cell, &creator).await;
    (cell, creator, group)
}

/// The epoch the cell holds the group at.
async fn epoch(cell: &TestCell, group: &TestGroup) -> u64 {
    let group_id: GroupId = group.group_id.parse().unwrap();
    let row = cell.state.store.group_get(group_id).await.unwrap();
    row.unwrap().epoch
}

/// A commit with nothing in it but its bytes, sent under `key`.
async fn plain_commit(cell: &TestCell, group: &TestGroup, key: &str) -> TestResponse {
    let (body, _) = group.commit_body(Vec::new(), &[]);
    cell.send(group.commit_request(key, &body)).await
}

fn detail(response: &TestResponse) -> String {
    response.json()["detail"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn create_group_starts_at_epoch_zero() {
    let (cell, _creator, group) = group_of_one().await;
    assert!(group.group_id.ends_with("@cell.test"));
    assert!(group.group_id.parse::<GroupId>().is_ok());
    assert_eq!(epoch(&cell, &group).await, 0);
}

#[tokio::test]
async fn create_with_a_bad_hash_or_member_ref_is_422() {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let hash = b64url(&[7u8; 32]);
    let member_ref = key_package_ref(b"key package", "cell.test");
    let elsewhere = key_package_ref(b"key package", "other.test");
    let cases = [
        (
            b64url(&[7u8; 31]),
            member_ref.clone(),
            "delivery token hash",
        ),
        (
            "not base64url!".to_owned(),
            member_ref,
            "delivery token hash",
        ),
        (hash.clone(), "no host".to_owned(), "member ref"),
        (hash, elsewhere, "member ref"),
    ];
    for (hash, member_ref, wrong) in cases {
        let body = json!({"delivery_token_hash": hash, "member_ref": member_ref});
        let response = creator
            .signed(&cell, Method::POST, GROUPS, Some(body))
            .await;
        assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(detail(&response), wrong);
    }
}

#[tokio::test]
async fn an_agent_cannot_create_a_group() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let agent = sponsor.store_agent(&cell, None).await;
    let member_ref = key_package_ref(b"key package", "cell.test");
    let body = json!({"delivery_token_hash": b64url(&[7u8; 32]), "member_ref": member_ref});
    let response = agent.signed(&cell, Method::POST, GROUPS, Some(body)).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn two_commits_for_one_epoch_one_wins() {
    let (cell, creator, group) = group_of_one().await;
    // Two different commits for epoch 0, at once.
    let (one, two) = tokio::join!(
        plain_commit(&cell, &group, "one"),
        plain_commit(&cell, &group, "two"),
    );
    let mut statuses = [one.status.as_u16(), two.status.as_u16()];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 409]);
    let won = if one.status == StatusCode::OK {
        one
    } else {
        two
    };
    assert_eq!(won.json()["epoch"], 1);
    assert_eq!(won.json()["group_id"], group.group_id);
    assert_eq!(epoch(&cell, &group).await, 1);
    // And one commit was fanned out, not two.
    assert_eq!(kinds(&mailbox(&cell, &creator).await), ["commit"]);
}

#[tokio::test]
async fn commit_reaches_every_current_member() {
    let (cell, creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    assert_eq!(group.add(&cell, &[&member]).await.status, StatusCode::OK);
    let (body, _) = group.commit_body(Vec::new(), &[]);
    let response = cell.send(group.commit_request("key", &body)).await;
    assert_eq!(response.status, StatusCode::OK);
    for client in [&creator, &member] {
        let lines = mailbox(&cell, client).await;
        let last = lines.last().unwrap();
        assert_eq!(last["kind"], "commit");
        assert_eq!(last["group_id"], group.group_id);
        assert_eq!(last["ciphertext"], body["commit"]);
    }
}

#[tokio::test]
async fn a_removed_member_gets_its_removal_and_nothing_after() {
    let (cell, creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    let refs = claimed_refs(&cell, &member).await;
    let welcomes = vec![welcome(&refs, b"welcome")];
    let added = group.commit(&cell, welcomes, &[]).await;
    assert_eq!(added.status, StatusCode::OK);
    assert_eq!(group.remove(&cell, &refs).await.status, StatusCode::OK);
    let after = group.commit(&cell, Vec::new(), &[]).await;
    assert_eq!(after.status, StatusCode::OK);
    // The commit that removes it is the last thing it is sent.
    assert_eq!(kinds(&mailbox(&cell, &member).await), ["welcome", "commit"]);
    let all = ["commit", "commit", "commit"];
    assert_eq!(kinds(&mailbox(&cell, &creator).await), all);
}

#[tokio::test]
async fn stale_token_after_a_commit_is_409_not_401() {
    let (cell, creator, mut group) = group_of_one().await;
    let behind = group.clone();
    let moved = group.commit(&cell, Vec::new(), &[]).await;
    assert_eq!(moved.status, StatusCode::OK);
    // A member that has not read that commit yet sends its own: it is
    // told to catch up, not that it is no member.
    let late = plain_commit(&cell, &behind, "fresh").await;
    assert_eq!(late.status, StatusCode::CONFLICT);
    assert_eq!(epoch(&cell, &group).await, 1);
    assert_eq!(kinds(&mailbox(&cell, &creator).await), ["commit"]);
}

#[tokio::test]
async fn token_two_epochs_old_is_401() {
    let (cell, _creator, mut group) = group_of_one().await;
    let first = group.clone();
    for _ in 0..2 {
        let moved = group.commit(&cell, Vec::new(), &[]).await;
        assert_eq!(moved.status, StatusCode::OK);
    }
    let old = plain_commit(&cell, &first, "fresh").await;
    assert_eq!(old.status, StatusCode::UNAUTHORIZED);
    assert_eq!(detail(&old), "delivery token");
}

#[tokio::test]
async fn retry_with_the_same_key_returns_the_first_answer() {
    let (cell, creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    let refs = claimed_refs(&cell, &member).await;
    let (body, next) = group.commit_body(vec![welcome(&refs, b"welcome")], &[]);
    let first = cell.send(group.commit_request("again", &body)).await;
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(first.headers[header::CONTENT_TYPE], "application/json");

    // The answer was lost: the client asks again with the token it had,
    // and once more when it has the next one.
    let retried = cell.send(group.commit_request("again", &body)).await;
    (group.token, group.epoch) = (next, 1);
    let later = cell.send(group.commit_request("again", &body)).await;
    for response in [&retried, &later] {
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(response.body, first.body);
    }
    assert_eq!(epoch(&cell, &group).await, 1);
    assert_eq!(kinds(&mailbox(&cell, &member).await), ["welcome"]);
    assert_eq!(kinds(&mailbox(&cell, &creator).await), ["commit"]);
}

#[tokio::test]
async fn same_key_with_an_unrelated_token_is_401() {
    let (cell, _creator, group) = group_of_one().await;
    let done = plain_commit(&cell, &group, "key").await;
    assert_eq!(done.status, StatusCode::OK);
    // A key is no proof: without a token of the group it gets nothing.
    let stranger = TestGroup {
        token: random_bytes(32).try_into().unwrap(),
        ..group.clone()
    };
    let asked = plain_commit(&cell, &stranger, "key").await;
    assert_eq!(asked.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn missing_idempotency_key_is_422() {
    let (cell, _creator, group) = group_of_one().await;
    let (body, _) = group.commit_body(Vec::new(), &[]);
    let mut bare = group.commit_request("key", &body);
    bare.headers_mut().remove("idempotency-key");
    let too_long = "k".repeat(129);
    let requests = [
        bare,
        group.commit_request("", &body),
        group.commit_request(&too_long, &body),
    ];
    for request in requests {
        let response = cell.send(request).await;
        assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(detail(&response), "idempotency key");
    }
    assert_eq!(epoch(&cell, &group).await, 0);
}

#[tokio::test]
async fn unknown_group_is_401() {
    let (cell, _creator, group) = group_of_one().await;
    // A token the cell knows, for a group it does not.
    let nowhere = TestGroup {
        group_id: GroupId::new("cell.test").unwrap().to_string(),
        ..group
    };
    let response = plain_commit(&cell, &nowhere, "key").await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    assert_eq!(detail(&response), "delivery token");
}

#[tokio::test]
async fn a_group_of_another_cell_is_404() {
    let (cell, _creator, group) = group_of_one().await;
    let elsewhere = group.group_id.replace("@cell.test", "@other.test");
    for group_id in [elsewhere.as_str(), "nonsense"] {
        let other = TestGroup {
            group_id: group_id.to_owned(),
            ..group.clone()
        };
        let response = plain_commit(&cell, &other, "key").await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{group_id}");
    }
}

#[tokio::test]
async fn a_commit_wakes_an_open_stream() {
    let (cell, _creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    assert_eq!(group.add(&cell, &[&member]).await.status, StatusCode::OK);
    let mut body = stream(&cell, &member, "").await;
    assert_eq!(next_line(&mut body).await["kind"], "welcome");
    no_line_within(&mut body, 50).await;

    let sent = group.commit(&cell, Vec::new(), &[]).await;
    assert_eq!(sent.status, StatusCode::OK);
    let line = next_line(&mut body).await;
    assert_eq!(line["kind"], "commit");
    assert_eq!(line["group_id"], group.group_id);
}

#[tokio::test]
async fn a_commit_whose_request_is_dropped_still_wakes_the_stream() {
    let (cell, creator, group) = group_of_one().await;
    let mut body = stream(&cell, &creator, "").await;
    // A line read before the commit: the stream has read once and waits,
    // so only a wake can bring the next.
    queue(&cell, creator.mailbox_id(&cell).await, b"sentinel").await;
    assert_eq!(next_line(&mut body).await["kind"], "message");
    no_line_within(&mut body, 50).await;

    // A member that hangs up: its commit is polled once, which starts the
    // write, and is then dropped, as a handler is when its client goes.
    let auth = GroupToken {
        group_id: group.group_id.parse().unwrap(),
        epoch: TokenEpoch::Current,
        group_epoch: group.epoch,
    };
    let (json, _) = group.commit_body(Vec::new(), &[]);
    let commit: Commit = serde_json::from_value(json).unwrap();
    let sent = service::groups::commit(&cell.state, auth, "dropped".to_owned(), commit);
    let mut sent = Box::pin(sent);
    let first = std::future::poll_fn(|cx| Poll::Ready(sent.as_mut().poll(cx))).await;
    assert!(first.is_pending());
    drop(sent);
    // The commit is written either way; what must not be lost is the wake.
    assert_eq!(next_line(&mut body).await["kind"], "commit");
}
