//! What a reference can do (docs/guidelines/keys.md K11;
//! docs/guidelines/delivery.md D15): a key package reference serves one
//! welcome, a last-resort one once per claim, a removal names a member, and
//! a removed device is sent nothing more.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::{Method, StatusCode};
use flare_server::address::{DeviceId, GroupId};
use flare_server::sweeper;
use serde_json::json;
use support::client::{TestClient, b64url, random_bytes};
use support::group::{TestGroup, claimed_refs, kinds, mailbox, token_hash, welcome};
use support::{TestCell, TestResponse, key_package_ref};

const DAY: i64 = 86_400;

/// A cell, an account's device on it, and a group that device opened.
async fn group_of_one() -> (TestCell, TestClient, TestGroup) {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let group = TestGroup::create(&cell, &creator).await;
    (cell, creator, group)
}

/// How many rows one sweep's job called `name` deleted.
async fn swept(cell: &TestCell, name: &str) -> u64 {
    let results = sweeper::run_once(&cell.state).await;
    let found = results.into_iter().find(|(job, _)| *job == name);
    found.unwrap().1.unwrap()
}

/// A 422 and what it says was wrong.
fn unprocessable(response: &TestResponse) -> String {
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    response.json()["detail"].as_str().unwrap().to_owned()
}

/// Publishes one last-resort key package for `client` and returns the
/// reference a welcome names it by.
async fn last_resort_ref(cell: &TestCell, client: &TestClient) -> Vec<String> {
    let bytes = random_bytes(64);
    let path = format!("/v1/devices/{}/key-packages", client.id());
    let body = json!({"key_packages": [], "last_resort": b64url(&bytes)});
    let response = client.signed(cell, Method::PUT, &path, Some(body)).await;
    assert_eq!(response.status, StatusCode::OK);
    vec![key_package_ref(&bytes, &cell.host)]
}

/// How many packages one claim on `member`'s account hands out.
async fn claim(cell: &TestCell, member: &TestClient) -> usize {
    let token = member.invite(cell).await;
    cell.claim(&token).await.key_packages().unwrap().len()
}

#[tokio::test]
async fn a_claimed_reference_serves_one_welcome() {
    let (cell, creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    let refs = claimed_refs(&cell, &member).await;
    let added = group.commit(&cell, vec![welcome(&refs, b"one")], &[]).await;
    assert_eq!(added.status, StatusCode::OK);
    // Whoever saw the reference, in the claim or in the commit, cannot put
    // the device into another group with it.
    let mut other = TestGroup::create(&cell, &creator).await;
    let refused = other.commit(&cell, vec![welcome(&refs, b"two")], &[]).await;
    assert_eq!(unprocessable(&refused), "key package ref");
    assert_eq!(kinds(&mailbox(&cell, &member).await), ["welcome"]);
}

#[tokio::test]
async fn a_last_resort_reference_serves_one_welcome_per_claim() {
    let (cell, creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    let refs = last_resort_ref(&cell, &member).await;
    // Known, but never handed out.
    let refused = group
        .commit(&cell, vec![welcome(&refs, b"zero")], &[])
        .await;
    assert_eq!(unprocessable(&refused), "key package ref");
    assert_eq!(claim(&cell, &member).await, 1);
    let added = group.commit(&cell, vec![welcome(&refs, b"one")], &[]).await;
    assert_eq!(added.status, StatusCode::OK);
    // That claim is used up; the next one serves the next group.
    let mut second = TestGroup::create(&cell, &creator).await;
    let refused = second
        .commit(&cell, vec![welcome(&refs, b"two")], &[])
        .await;
    assert_eq!(unprocessable(&refused), "key package ref");
    assert_eq!(claim(&cell, &member).await, 1);
    let added = second
        .commit(&cell, vec![welcome(&refs, b"two")], &[])
        .await;
    assert_eq!(added.status, StatusCode::OK);

    // A claim nobody welcomed is swept after 30 days, and the package is
    // still handed out.
    assert_eq!(claim(&cell, &member).await, 1);
    cell.advance(30 * DAY);
    assert_eq!(swept(&cell, "key_packages").await, 1);
    let mut third = TestGroup::create(&cell, &creator).await;
    let refused = third
        .commit(&cell, vec![welcome(&refs, b"three")], &[])
        .await;
    assert_eq!(unprocessable(&refused), "key package ref");
    assert_eq!(claim(&cell, &member).await, 1);
    let added = third
        .commit(&cell, vec![welcome(&refs, b"three")], &[])
        .await;
    assert_eq!(added.status, StatusCode::OK);
    assert_eq!(kinds(&mailbox(&cell, &member).await), ["welcome"; 3]);
}

#[tokio::test]
async fn a_replaced_last_resort_still_serves_its_claims() {
    let (cell, _creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    let refs = last_resort_ref(&cell, &member).await;
    assert_eq!(claim(&cell, &member).await, 1);
    // The device rotates its last resort, as MLS advises, before the
    // claimer commits.
    let newer = last_resort_ref(&cell, &member).await;
    let added = group.commit(&cell, vec![welcome(&refs, b"one")], &[]).await;
    assert_eq!(added.status, StatusCode::OK);
    // The old one is never handed out again.
    let token = member.invite(&cell).await;
    let packages = cell.claim(&token).await.key_packages().unwrap();
    let handed: Vec<String> = packages
        .iter()
        .map(|bytes| key_package_ref(bytes, &cell.host))
        .collect();
    assert_eq!(handed, newer);
}

/// A claimed package for `client` written straight into the database: what
/// a pairing's decision will store for an agent (task 13).
fn claimed_for(cell: &TestCell, client: &TestClient) -> Vec<String> {
    let reference = key_package_ref(&random_bytes(64), &cell.host);
    let conn = rusqlite::Connection::open(&cell.state.config.db).unwrap();
    let sql = "INSERT INTO key_packages (ref, device_id, bytes, claimed_at) \
               VALUES (?1, ?2, x'', 1)";
    conn.execute(sql, rusqlite::params![reference, client.id()])
        .unwrap();
    vec![reference]
}

#[tokio::test]
async fn an_agent_welcome_sets_agent_id() {
    let (cell, creator, mut group) = group_of_one().await;
    let agent = creator.store_agent(&cell, None).await;
    // A contact token hands out no agent's package.
    let refs = claimed_for(&cell, &agent);
    let group_id: GroupId = group.group_id.parse().unwrap();
    let has_agent = || {
        let store = &cell.state.store;
        store.group_has_agent(group_id.clone(), agent.id().to_owned())
    };
    assert!(!has_agent().await.unwrap());
    let added = group
        .commit(&cell, vec![welcome(&refs, b"welcome")], &[])
        .await;
    assert_eq!(added.status, StatusCode::OK);
    assert!(has_agent().await.unwrap());
    assert_eq!(kinds(&mailbox(&cell, &agent).await), ["welcome"]);
}

#[tokio::test]
async fn a_removal_of_no_member_is_422_and_changes_nothing() {
    let (cell, _creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    assert_eq!(group.add(&cell, &[&member]).await.status, StatusCode::OK);
    let stranger = vec![key_package_ref(b"no member", &cell.host)];
    let refused = group.remove(&cell, &stranger).await;
    assert_eq!(unprocessable(&refused), "key package ref");
    assert_eq!(group.epoch, 1);
    assert_eq!(kinds(&mailbox(&cell, &member).await), ["welcome"]);
}

#[tokio::test]
async fn welcomed_and_removed_count_against_one_hundred() {
    let (cell, _creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    let refs = claimed_refs(&cell, &member).await;
    let removed: Vec<String> = (0..100u8)
        .map(|byte| key_package_ref(&[byte], &cell.host))
        .collect();
    let refused = group
        .commit(&cell, vec![welcome(&refs, b"welcome")], &removed)
        .await;
    assert_eq!(unprocessable(&refused), "too many key package refs");
}

#[tokio::test]
async fn a_removed_device_is_sent_nothing_more() {
    let (cell, _creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    assert_eq!(group.add(&cell, &[&member]).await.status, StatusCode::OK);
    // A second device keeps the account: removing its last one deletes it.
    member.add_device(&cell).await;
    let mailbox_id = member.mailbox_id(&cell).await;
    let identity_key = member.identity.verifying_key().to_bytes();
    let device_id: DeviceId = member.id().parse().unwrap();
    let removed = cell.state.store.device_remove(identity_key, device_id, 0);
    assert_eq!(removed.await.unwrap(), Some(mailbox_id));
    let before = cell.state.store.held(mailbox_id).await.unwrap().next;
    // Its member row stays until a commit removes it; it is sent nothing.
    assert_eq!(
        group.commit(&cell, Vec::new(), &[]).await.status,
        StatusCode::OK
    );
    let after = cell.state.store.held(mailbox_id).await.unwrap();
    assert_eq!((after.oldest, after.next), (None, before));
}

#[tokio::test]
async fn a_creator_handle_that_is_a_key_package_is_422() {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let published = creator.publish_key_packages(&cell, 1).await;
    let member_ref = key_package_ref(&published[0], &cell.host);
    let token = [9u8; 32];
    let body = json!({"delivery_token_hash": token_hash(&token), "member_ref": member_ref});
    let refused = creator
        .signed(&cell, Method::POST, "/v1/groups", Some(body))
        .await;
    assert_eq!(unprocessable(&refused), "member ref");
}
