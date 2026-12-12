//! Handles (docs/guidelines/keys.md K5, K6, K7): one per account, unique on
//! the cell, each change a leaf of the key log, held for its last key for 30
//! days once freed, limited per account, and a lookup with a proof a client
//! checks against a signed head, answered as that head has it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::StatusCode;
use flare_server::auth::tokens::b64;
use flare_server::keylog::leaf::{Leaf, account_input, slot_of};
use flare_server::keylog::log;
use flare_server::keylog::tree::{self, Hash};
use support::client::TestClient;
use support::keylog::{
    bytes, directory_key, get, key, opening_for, pin_vrf_key, remove_handle, take_handle,
    verify_lookup,
};
use support::{TestCell, TestResponse};

/// A lookup as the head has it now.
async fn lookup_now(cell: &TestCell, handle: &str) -> TestResponse {
    get(cell, &format!("/v1/handles/{handle}")).await
}

/// A lookup once the log has settled.
async fn lookup(cell: &TestCell, handle: &str) -> TestResponse {
    cell.advance(log::SETTLE_SECS);
    lookup_now(cell, handle).await
}

async fn take(cell: &TestCell, client: &TestClient, handle: &str) -> StatusCode {
    take_handle(cell, client, handle).await.status
}

async fn remove(cell: &TestCell, client: &TestClient, handle: &str) -> StatusCode {
    remove_handle(cell, client, handle).await.status
}

/// The log's size once it has settled.
async fn log_size(cell: &TestCell) -> u64 {
    cell.advance(log::SETTLE_SECS);
    get(cell, "/v1/key-log/head").await.json()["size"]
        .as_u64()
        .unwrap()
}

#[tokio::test]
async fn take_then_lookup_returns_key_home_and_proof() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    assert_eq!(take(&cell, &client, "sam").await, StatusCode::OK);
    let found = lookup(&cell, "sam").await;
    assert_eq!(found.status, StatusCode::OK);
    let record = found.json();
    assert_eq!(record["handle"], "sam");
    assert_eq!(record["identity_key"], b64(&key(&client)));
    assert_eq!(record["home"], "cell.test");
    // The key leaf, the account's, then the handle's: the handle is the third.
    let proof = &record["log_proof"];
    let size = proof["head"]["size"].as_u64().unwrap();
    assert_eq!((size, proof["index"].as_u64().unwrap()), (3, 2));
    assert_eq!(bytes(&proof["opening"]), opening_for(&client, "sam"));
    let cell_key = directory_key(&cell).await;
    let vrf_key = pin_vrf_key(&cell, &cell_key).await;
    assert!(verify_lookup(&record, "sam", &cell_key, &vrf_key));
}

#[tokio::test]
async fn a_lookup_answers_as_the_head_has_it() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    assert_eq!(take(&cell, &client, "sam").await, StatusCode::OK);
    // Not in a head yet, then found.
    assert_eq!(lookup_now(&cell, "sam").await.status, StatusCode::NOT_FOUND);
    cell.advance(log::SETTLE_SECS);
    assert_eq!(lookup_now(&cell, "sam").await.status, StatusCode::OK);
    // Freed: still found until the tombstone settles.
    assert_eq!(remove(&cell, &client, "sam").await, StatusCode::NO_CONTENT);
    assert_eq!(lookup_now(&cell, "sam").await.status, StatusCode::OK);
    cell.advance(log::SETTLE_SECS);
    assert_eq!(lookup_now(&cell, "sam").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn lookup_with_from_proves_the_head_extends_it() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let first = log_size(&cell).await;
    let earlier = get(&cell, "/v1/key-log/head").await.json();
    assert_eq!(take(&cell, &client, "sam").await, StatusCode::OK);
    TestClient::new_account(&cell).await;
    cell.advance(log::SETTLE_SECS);
    let found = get(&cell, &format!("/v1/handles/sam?from={first}")).await;
    let head = &found.json()["log_proof"]["head"];
    let second = head["size"].as_u64().unwrap();
    let proof: Vec<Hash> = head["consistency"]
        .as_array()
        .unwrap()
        .iter()
        .map(bytes)
        .collect();
    let (old, new) = (bytes::<32>(&earlier["root"]), bytes::<32>(&head["root"]));
    assert!(tree::verify_consistency(first, second, &old, &new, &proof));
    let ahead = get(&cell, &format!("/v1/handles/sam?from={}", second + 1)).await;
    assert_eq!(ahead.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn taken_by_another_account_is_409() {
    let cell = TestCell::start().await;
    let (sam, other) = (
        TestClient::new_account(&cell).await,
        TestClient::new_account(&cell).await,
    );
    assert_eq!(take(&cell, &sam, "sam").await, StatusCode::OK);
    assert_eq!(take(&cell, &other, "sam").await, StatusCode::CONFLICT);
    assert_eq!(
        lookup(&cell, "sam").await.json()["identity_key"],
        b64(&key(&sam))
    );
}

#[tokio::test]
async fn taking_my_own_handle_again_is_200_without_a_new_leaf() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let first = take_handle(&cell, &client, "sam").await;
    assert_eq!(first.status, StatusCode::OK);
    let size = log_size(&cell).await;
    // Another device of the same account is the same account.
    let laptop = client.add_device(&cell).await;
    let again = take_handle(&cell, &laptop, "sam").await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(again.json()["slot"], first.json()["slot"]);
    assert_eq!(log_size(&cell).await, size);
}

#[tokio::test]
async fn changing_frees_the_old_handle() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    assert_eq!(take(&cell, &client, "sam").await, StatusCode::OK);
    let size = log_size(&cell).await;
    assert_eq!(take(&cell, &client, "samuel").await, StatusCode::OK);
    // A tombstone for the old one and a leaf for the new.
    assert_eq!(log_size(&cell).await, size + 2);
    assert_eq!(lookup(&cell, "sam").await.status, StatusCode::NOT_FOUND);
    assert_eq!(lookup(&cell, "samuel").await.status, StatusCode::OK);
    // Held for its last key: nobody else takes it for 30 days.
    let third = TestClient::new_account(&cell).await;
    assert_eq!(take(&cell, &third, "sam").await, StatusCode::CONFLICT);
    cell.advance(30 * 86_400);
    assert_eq!(take(&cell, &third, "sam").await, StatusCode::OK);
}

#[tokio::test]
async fn a_freed_handle_is_its_last_holders_to_take_back() {
    let cell = TestCell::start().await;
    let (sam, other) = (
        TestClient::new_account(&cell).await,
        TestClient::new_account(&cell).await,
    );
    assert_eq!(take(&cell, &sam, "sam").await, StatusCode::OK);
    assert_eq!(remove(&cell, &sam, "sam").await, StatusCode::NO_CONTENT);
    cell.advance(30 * 86_400 - 1);
    assert_eq!(take(&cell, &other, "sam").await, StatusCode::CONFLICT);
    assert_eq!(take(&cell, &sam, "sam").await, StatusCode::OK);
}

#[tokio::test]
async fn too_many_handle_changes_are_429_and_append_nothing() {
    let cell = TestCell::start_limited().await;
    let client = TestClient::new_account(&cell).await;
    for handle in ["sam", "samuel", "sammy"] {
        assert_eq!(take(&cell, &client, handle).await, StatusCode::OK);
    }
    let size = log_size(&cell).await;
    assert_eq!(
        take(&cell, &client, "sam_2").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        remove(&cell, &client, "sammy").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(log_size(&cell).await, size);
    // One back an hour.
    cell.advance(3600);
    assert_eq!(take(&cell, &client, "sam_2").await, StatusCode::OK);
}

#[tokio::test]
async fn remove_frees_it_and_appends_a_tombstone() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let taken = take_handle(&cell, &client, "sam").await.json();
    let size = log_size(&cell).await;
    assert_eq!(remove(&cell, &client, "sam").await, StatusCode::NO_CONTENT);
    assert_eq!(log_size(&cell).await, size + 1);
    assert_eq!(lookup(&cell, "sam").await.status, StatusCode::NOT_FOUND);
    // The key leaf, the account, the handle, then its tombstone, each
    // rebuilt as a client would.
    let cell_key = directory_key(&cell).await;
    let vrf_key = pin_vrf_key(&cell, &cell_key).await;
    let account = get(
        &cell,
        &format!("/v1/key-log/accounts/{}", b64(&key(&client))),
    )
    .await;
    let account = account.json();
    let proved = vrf_key.verify(&account_input(&key(&client)), &bytes(&account["vrf_proof"]));
    let account_slot = slot_of(&proved.unwrap());
    let (slot, opening) = (bytes(&taken["slot"]), opening_for(&client, "sam"));
    let leaves: Vec<_> = [
        Leaf::key(&vrf_key.to_bytes()),
        Leaf::account(account_slot, bytes(&account["opening"]), key(&client)),
        Leaf::binding(slot, opening, key(&client)),
        Leaf::tombstone(slot, opening, key(&client)),
    ]
    .iter()
    .map(Leaf::hash)
    .collect();
    let head = get(&cell, "/v1/key-log/head").await.json();
    assert_eq!(bytes::<32>(&head["root"]), tree::root(&leaves));
    // Taken again, its proof is of the newest leaf.
    assert_eq!(take(&cell, &client, "sam").await, StatusCode::OK);
    let record = lookup(&cell, "sam").await.json();
    let size = record["log_proof"]["head"]["size"].as_u64().unwrap();
    assert_eq!(record["log_proof"]["index"].as_u64().unwrap(), size - 1);
    assert!(verify_lookup(&record, "sam", &cell_key, &vrf_key));
}

#[tokio::test]
async fn removing_a_handle_i_do_not_hold_changes_nothing() {
    let cell = TestCell::start().await;
    let (sam, other) = (
        TestClient::new_account(&cell).await,
        TestClient::new_account(&cell).await,
    );
    assert_eq!(take(&cell, &sam, "sam").await, StatusCode::OK);
    let size = log_size(&cell).await;
    assert_eq!(remove(&cell, &other, "sam").await, StatusCode::NO_CONTENT);
    assert_eq!(
        remove(&cell, &other, "nobody").await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(log_size(&cell).await, size);
    assert_eq!(lookup(&cell, "sam").await.status, StatusCode::OK);
}

#[tokio::test]
async fn invalid_handle_is_422_on_take_and_404_on_lookup() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let long = "a".repeat(33);
    for handle in ["Ab", "ab", long.as_str(), "a-b", "Sam", "support", "flare"] {
        let taken = take(&cell, &client, handle).await;
        assert_eq!(taken, StatusCode::UNPROCESSABLE_ENTITY, "{handle}");
        assert_eq!(lookup(&cell, handle).await.status, StatusCode::NOT_FOUND);
    }
    assert_eq!(take(&cell, &client, &"a".repeat(32)).await, StatusCode::OK);
}

#[tokio::test]
async fn an_agent_cannot_take_or_remove_a_handle() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    assert_eq!(take(&cell, &sponsor, "sam").await, StatusCode::OK);
    let agent = sponsor.store_agent(&cell, None).await;
    assert_eq!(take(&cell, &agent, "agent").await, StatusCode::FORBIDDEN);
    assert_eq!(remove(&cell, &agent, "sam").await, StatusCode::FORBIDDEN);
    assert_eq!(lookup(&cell, "sam").await.status, StatusCode::OK);
    assert_eq!(lookup(&cell, "agent").await.status, StatusCode::NOT_FOUND);
}
