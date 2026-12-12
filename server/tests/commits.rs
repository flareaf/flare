//! What a commit carries (docs/guidelines/delivery.md D1, D3, D15, D17;
//! ARCHITECTURE.md §5): a welcome reaches each device it names once, a
//! reference the cell cannot use refuses the whole commit, a commit has its
//! sizes, and the answers kept for retries are swept.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::{StatusCode, header};
use flare_server::address::GroupId;
use flare_server::sweeper;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::client::{TestClient, b64url, random_bytes};
use support::group::{TestGroup, claimed_refs, kinds, mailbox, welcome};
use support::{TestCell, TestResponse, key_package_ref};

const DAY: i64 = 86_400;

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

/// How many rows one sweep's job called `name` deleted.
async fn swept(cell: &TestCell, name: &str) -> u64 {
    let results = sweeper::run_once(&cell.state).await;
    let found = results.into_iter().find(|(job, _)| *job == name);
    found.unwrap().1.unwrap()
}

/// `n` references of this cell that name no key package.
fn made_up(n: u8) -> Vec<String> {
    let reference = |byte: u8| key_package_ref(&[byte], "cell.test");
    (0..n).map(reference).collect()
}

/// A 422 and what it says was wrong.
fn unprocessable(response: &TestResponse) -> String {
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    response.json()["detail"].as_str().unwrap().to_owned()
}

/// A commit with nothing in it.
async fn plain(cell: &TestCell, group: &mut TestGroup) -> StatusCode {
    group.commit(cell, Vec::new(), &[]).await.status
}

#[tokio::test]
async fn welcome_reaches_the_new_member_and_not_the_commit() {
    let (cell, creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    let refs = claimed_refs(&cell, &member).await;
    let bytes = random_bytes(80);
    let added = group.commit(&cell, vec![welcome(&refs, &bytes)], &[]).await;
    assert_eq!(added.status, StatusCode::OK);
    assert_eq!(added.json()["epoch"], 1);

    let lines = mailbox(&cell, &member).await;
    assert_eq!(kinds(&lines), ["welcome"]);
    assert_eq!(lines[0]["group_id"], group.group_id);
    assert_eq!(lines[0]["ciphertext"], b64url(&bytes));
    assert_eq!(kinds(&mailbox(&cell, &creator).await), ["commit"]);
}

#[tokio::test]
async fn a_welcomed_member_receives_the_next_commit() {
    let (cell, _creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    assert_eq!(group.add(&cell, &[&member]).await.status, StatusCode::OK);
    assert_eq!(plain(&cell, &mut group).await, StatusCode::OK);
    assert_eq!(kinds(&mailbox(&cell, &member).await), ["welcome", "commit"]);
}

#[tokio::test]
async fn one_welcome_reaches_every_device_it_names() {
    let (cell, _creator, mut group) = group_of_one().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    let other = TestClient::new_account(&cell).await;
    second.publish_key_packages(&cell, 1).await;
    let mut refs = claimed_refs(&cell, &first).await;
    refs.extend(claimed_refs(&cell, &other).await);
    assert_eq!(refs.len(), 3);

    let bytes = random_bytes(64);
    let added = group.commit(&cell, vec![welcome(&refs, &bytes)], &[]).await;
    assert_eq!(added.status, StatusCode::OK);
    for client in [&first, &second, &other] {
        let lines = mailbox(&cell, client).await;
        assert_eq!(kinds(&lines), ["welcome"]);
        assert_eq!(lines[0]["ciphertext"], b64url(&bytes));
    }
    assert_eq!(plain(&cell, &mut group).await, StatusCode::OK);
    for client in [&first, &second, &other] {
        assert_eq!(kinds(&mailbox(&cell, client).await), ["welcome", "commit"]);
    }
}

#[tokio::test]
async fn a_device_named_by_two_references_gets_the_welcome_once() {
    let (cell, _creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    let mut refs = claimed_refs(&cell, &member).await;
    refs.extend(claimed_refs(&cell, &member).await);
    assert_eq!(refs.len(), 2);
    let added = group
        .commit(&cell, vec![welcome(&refs, b"welcome")], &[])
        .await;
    assert_eq!(added.status, StatusCode::OK);
    assert_eq!(kinds(&mailbox(&cell, &member).await), ["welcome"]);
    assert_eq!(plain(&cell, &mut group).await, StatusCode::OK);
    assert_eq!(kinds(&mailbox(&cell, &member).await), ["welcome", "commit"]);

    // Both references are members: with one removed the device still is.
    assert_eq!(group.remove(&cell, &refs[..1]).await.status, StatusCode::OK);
    assert_eq!(plain(&cell, &mut group).await, StatusCode::OK);
    let all = ["welcome", "commit", "commit", "commit"];
    assert_eq!(kinds(&mailbox(&cell, &member).await), all);
}

#[tokio::test]
async fn two_welcomes_in_one_commit_each_reach_their_own() {
    let (cell, _creator, mut group) = group_of_one().await;
    let ana = TestClient::new_account(&cell).await;
    let ben = TestClient::new_account(&cell).await;
    let welcomes = vec![
        welcome(&claimed_refs(&cell, &ana).await, b"for ana"),
        welcome(&claimed_refs(&cell, &ben).await, b"for ben"),
    ];
    let added = group.commit(&cell, welcomes, &[]).await;
    assert_eq!(added.status, StatusCode::OK);
    for (client, bytes) in [(&ana, &b"for ana"[..]), (&ben, b"for ben")] {
        let lines = mailbox(&cell, client).await;
        assert_eq!(kinds(&lines), ["welcome"]);
        assert_eq!(lines[0]["ciphertext"], b64url(bytes));
    }
}

#[tokio::test]
async fn a_welcome_without_a_reference_is_422() {
    let (cell, _creator, mut group) = group_of_one().await;
    let refused = group
        .commit(&cell, vec![welcome(&[], b"welcome")], &[])
        .await;
    assert_eq!(unprocessable(&refused), "welcome without a key package ref");
    assert_eq!(epoch(&cell, &group).await, 0);
}

#[tokio::test]
async fn a_reference_named_twice_in_a_commit_is_422() {
    let (cell, _creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    let refs = claimed_refs(&cell, &member).await;
    let twice = [refs[0].clone(), refs[0].clone()];
    let in_one = vec![welcome(&twice, b"welcome")];
    let in_two = vec![welcome(&refs, b"one"), welcome(&refs, b"two")];
    for welcomes in [in_one, in_two] {
        let refused = group.commit(&cell, welcomes, &[]).await;
        assert_eq!(unprocessable(&refused), "key package ref");
    }
    assert_eq!(epoch(&cell, &group).await, 0);
    assert!(mailbox(&cell, &member).await.is_empty());
}

#[tokio::test]
async fn more_than_100_references_is_422() {
    let (cell, _creator, mut group) = group_of_one().await;
    let over = vec![welcome(&made_up(101), b"welcome")];
    let refused = group.commit(&cell, over, &[]).await;
    assert_eq!(unprocessable(&refused), "too many key package refs");
    // A hundred are let through to the cell, which knows none of them.
    let most = vec![welcome(&made_up(100), b"welcome")];
    let refused = group.commit(&cell, most, &[]).await;
    assert_eq!(unprocessable(&refused), "key package ref");
    assert_eq!(epoch(&cell, &group).await, 0);
}

#[tokio::test]
async fn welcome_for_an_unclaimed_reference_is_422_and_changes_nothing() {
    let (cell, creator, mut group) = group_of_one().await;
    let good = TestClient::new_account(&cell).await;
    let other = TestClient::new_account(&cell).await;
    let mut refs = claimed_refs(&cell, &good).await;
    // Published, and handed out to nobody.
    let waiting = other.publish_key_packages(&cell, 1).await;
    refs.push(key_package_ref(&waiting[0], &cell.host));
    let refused = group
        .commit(&cell, vec![welcome(&refs, b"welcome")], &[])
        .await;
    assert_eq!(unprocessable(&refused), "key package ref");
    assert_eq!(epoch(&cell, &group).await, 0);
    for client in [&good, &other, &creator] {
        assert!(mailbox(&cell, client).await.is_empty());
    }
}

#[tokio::test]
async fn a_reference_swept_after_thirty_days_is_422() {
    let (cell, _creator, mut group) = group_of_one().await;
    let early = TestClient::new_account(&cell).await;
    let late = TestClient::new_account(&cell).await;
    assert_eq!(group.add(&cell, &[&early]).await.status, StatusCode::OK);
    let refs = claimed_refs(&cell, &late).await;
    cell.advance(30 * DAY);
    // The latecomer's claimed row; the member's went with its welcome.
    assert_eq!(swept(&cell, "key_packages").await, 1);

    let refused = group
        .commit(&cell, vec![welcome(&refs, b"welcome")], &[])
        .await;
    assert_eq!(unprocessable(&refused), "key package ref");
    assert_eq!(epoch(&cell, &group).await, 1);
    assert!(mailbox(&cell, &late).await.is_empty());
    // A member needs its row no longer: it was welcomed before the sweep.
    assert_eq!(plain(&cell, &mut group).await, StatusCode::OK);
    assert_eq!(kinds(&mailbox(&cell, &early).await), ["welcome", "commit"]);
}

#[tokio::test]
async fn welcome_for_a_current_member_is_422() {
    let (cell, _creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    let refs = claimed_refs(&cell, &member).await;
    let added = group
        .commit(&cell, vec![welcome(&refs, b"welcome")], &[])
        .await;
    assert_eq!(added.status, StatusCode::OK);
    let again = group
        .commit(&cell, vec![welcome(&refs, b"again")], &[])
        .await;
    assert_eq!(unprocessable(&again), "key package ref");
    assert_eq!(epoch(&cell, &group).await, 1);
    assert_eq!(kinds(&mailbox(&cell, &member).await), ["welcome"]);
}

#[tokio::test]
async fn an_oversize_commit_or_welcome_is_413() {
    let (cell, creator, group) = group_of_one().await;
    let over = b64url(&vec![0u8; cell.state.config.max_handshake_bytes + 1]);
    let (mut commit, _) = group.commit_body(Vec::new(), &[]);
    commit["commit"] = json!(over);
    let one = json!({"key_package_refs": made_up(1), "welcome": over});
    let (with_welcome, _) = group.commit_body(vec![one], &[]);
    for (body, what) in [(commit, "commit"), (with_welcome, "welcome")] {
        let response = cell.send(group.commit_request(what, &body)).await;
        assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(response.json()["detail"], what);
    }
    assert_eq!(epoch(&cell, &group).await, 0);
    assert!(mailbox(&cell, &creator).await.is_empty());
}

#[tokio::test]
async fn a_body_over_two_mebibytes_is_413() {
    let (cell, _creator, group) = group_of_one().await;
    // Each welcome is as large as a message may be; together they are more
    // than a body may be.
    let full = b64url(&vec![0u8; cell.state.config.max_message_bytes]);
    let mut welcomes: Vec<Value> = Vec::new();
    while welcomes.len() * full.len() <= flare_server::MAX_BODY {
        let named = &made_up(u8::try_from(welcomes.len()).unwrap() + 1)[welcomes.len()..];
        welcomes.push(json!({"key_package_refs": named, "welcome": full}));
    }
    let (body, _) = group.commit_body(welcomes, &[]);
    let response = cell.send(group.commit_request("large", &body)).await;
    assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
    let problem = "application/problem+json";
    assert_eq!(response.headers[header::CONTENT_TYPE], problem);
    assert_eq!(epoch(&cell, &group).await, 0);
}

#[tokio::test]
async fn sweeper_removes_old_idempotency_rows() {
    let (cell, _creator, group) = group_of_one().await;
    let (body, _) = group.commit_body(Vec::new(), &[]);
    let done = cell.send(group.commit_request("kept", &body)).await;
    assert_eq!(done.status, StatusCode::OK);
    let scope = format!("commit:{}", group.group_id);
    // Kept under the key and the digest of the commit's text.
    let text = body["commit"].as_str().unwrap();
    let key = format!("kept#{}", b64url(&Sha256::digest(text.as_bytes())));
    let kept = || {
        let store = &cell.state.store;
        store.idempotency_get(scope.clone(), key.clone())
    };
    assert!(kept().await.unwrap().is_some());
    // An answer is kept as long as undelivered ciphertext: 30 days.
    cell.advance(30 * DAY);
    assert_eq!(swept(&cell, "idempotency").await, 0);
    cell.advance(DAY);
    assert_eq!(swept(&cell, "idempotency").await, 1);
    assert!(kept().await.unwrap().is_none());
}
