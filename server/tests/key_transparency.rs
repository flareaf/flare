//! Key transparency on one cell (docs/guidelines/keys.md K5, K6; decision
//! 42): a lookup a client verifies end to end, the VRF key as the log's
//! first leaf, an account's proof asked for by key, the take that answers
//! its slot, the removal that needs its binding's opening, and logs and
//! pages that name no handle, no key and no opening.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::{Method, StatusCode};
use ed25519_dalek::{Signer, SigningKey};
use flare_server::auth::tokens::b64;
use flare_server::keylog::leaf::Leaf;
use flare_server::keylog::log::{SETTLE_SECS, head_message};
use flare_server::keylog::tree;
use flare_vrf::SecretKey;
use serde_json::{Value, json};
use support::TestCell;
use support::client::{TestClient, b64url};
use support::keylog::{
    append, bytes, directory_key, get, key, opening_for, pin_vrf_key, remove_handle, take_handle,
    taken_slot, verify_account, verify_head, verify_lookup,
};
use support::logs::capture;
use support::monitor::Monitor;

/// The log's size once it has settled.
async fn log_size(cell: &TestCell) -> u64 {
    cell.advance(SETTLE_SECS);
    let head = get(cell, "/v1/key-log/head").await.json();
    head["size"].as_u64().unwrap()
}

/// `value`'s bytes with the first one flipped, as base64url.
fn flipped(value: &Value) -> Value {
    let mut changed = bytes::<32>(value);
    changed[0] ^= 1;
    json!(b64(&changed))
}

#[tokio::test]
async fn a_lookup_verifies_end_to_end() {
    let cell = TestCell::start().await;
    let sam = TestClient::new_account(&cell).await;
    assert_eq!(take_handle(&cell, &sam, "sam").await.status, StatusCode::OK);
    cell.advance(SETTLE_SECS);
    let record = get(&cell, "/v1/handles/sam").await.json();
    let cell_key = directory_key(&cell).await;
    let vrf_key = pin_vrf_key(&cell, &cell_key).await;
    assert!(verify_lookup(&record, "sam", &cell_key, &vrf_key));
    let mut opening = record.clone();
    opening["log_proof"]["opening"] = flipped(&record["log_proof"]["opening"]);
    let mut proof = record.clone();
    let mut pi = bytes::<80>(&record["log_proof"]["vrf_proof"]);
    pi[40] ^= 1;
    proof["log_proof"]["vrf_proof"] = json!(b64(&pi));
    let mut index = record.clone();
    index["log_proof"]["index"] = json!(1);
    let mut path = record.clone();
    path["log_proof"]["inclusion"][0] = flipped(&record["log_proof"]["inclusion"][0]);
    for changed in [opening, proof, index, path] {
        assert!(!verify_lookup(&changed, "sam", &cell_key, &vrf_key));
    }
    // Another handle's valid record, as the answer to a lookup of `sam`:
    // as it came, and relabelled with the handle asked for.
    let tom = TestClient::new_account(&cell).await;
    assert_eq!(take_handle(&cell, &tom, "tom").await.status, StatusCode::OK);
    cell.advance(SETTLE_SECS);
    let other = get(&cell, "/v1/handles/tom").await.json();
    assert!(verify_lookup(&other, "tom", &cell_key, &vrf_key));
    let mut relabelled = other.clone();
    relabelled["handle"] = json!("sam");
    for answer in [other, relabelled] {
        assert!(!verify_lookup(&answer, "sam", &cell_key, &vrf_key));
    }
}

#[tokio::test]
async fn the_vrf_key_is_the_logs_first_leaf() {
    let cell = TestCell::start().await;
    let sam = TestClient::new_account(&cell).await;
    assert_eq!(take_handle(&cell, &sam, "sam").await.status, StatusCode::OK);
    cell.advance(SETTLE_SECS);
    let cell_key = directory_key(&cell).await;
    // The pin: leaf 0 of kind 4, proved by `head?from=1`, its key the one
    // every head names.
    let vrf_key = pin_vrf_key(&cell, &cell_key).await;
    let head = get(&cell, "/v1/key-log/head").await.json();
    assert_eq!(head["vrf_key"], b64(&vrf_key.to_bytes()));
    let mut monitor = Monitor::start(&cell, cell_key).await;
    let mut leaves = monitor.catch_up(&cell).await.unwrap();
    // A second key leaf, as a directory that turned to another key would
    // append it.
    let other = SecretKey::from_seed(&[0x44; 32]).public();
    let second = append(&cell, Leaf::key(&other.to_bytes())).await;
    cell.advance(SETTLE_SECS);
    leaves.extend(monitor.catch_up(&cell).await.unwrap());
    let report = Monitor::report(&leaves, ([1; 32], 0), ([0; 32], key(&sam)), &[]);
    assert_eq!(report.foreign_keys, vec![second]);
    // A head signed by the directory's key that names another VRF key.
    let mut record = get(&cell, "/v1/handles/sam").await.json();
    assert!(verify_lookup(&record, "sam", &cell_key, &vrf_key));
    let signing = std::fs::read(&cell.state.config.cell_key).unwrap();
    let signing = SigningKey::from_bytes(&signing.try_into().unwrap());
    let (size, root, as_of) = verify_head(&record["log_proof"]["head"], &cell_key, None).unwrap();
    let message = head_message(size, &root, u64::try_from(as_of).unwrap());
    let head = &mut record["log_proof"]["head"];
    head["vrf_key"] = json!(b64(&other.to_bytes()));
    head["signature"] = json!(b64(&signing.sign(&message).to_bytes()));
    assert!(verify_head(head, &cell_key, None).is_some());
    assert!(!verify_lookup(&record, "sam", &cell_key, &vrf_key));
}

#[tokio::test]
async fn an_accounts_proof_ties_to_the_clients_head() {
    let cell = TestCell::start().await;
    let ana = TestClient::new_account(&cell).await;
    cell.advance(SETTLE_SECS);
    let held = get(&cell, "/v1/key-log/head").await.json();
    let held_size = held["size"].as_u64().unwrap();
    TestClient::new_account(&cell).await;
    cell.advance(SETTLE_SECS);
    let cell_key = directory_key(&cell).await;
    let vrf_key = pin_vrf_key(&cell, &cell_key).await;
    let path = format!("/v1/key-log/accounts/{}?from={held_size}", b64(&key(&ana)));
    let proof = get(&cell, &path).await.json();
    assert!(verify_account(&proof, key(&ana), &cell_key, &vrf_key));
    assert!(!verify_account(&proof, [9; 32], &cell_key, &vrf_key));
    let head = &proof["head"];
    let consistency: Vec<_> = head["consistency"]
        .as_array()
        .unwrap()
        .iter()
        .map(bytes)
        .collect();
    let (size, root) = (head["size"].as_u64().unwrap(), bytes(&head["root"]));
    assert!(tree::verify_consistency(
        held_size,
        size,
        &bytes(&held["root"]),
        &root,
        &consistency
    ));
    // No account, or one made in the last few seconds: 404.
    let none = get(&cell, &format!("/v1/key-log/accounts/{}", b64(&[9; 32]))).await;
    assert_eq!(none.status, StatusCode::NOT_FOUND);
    let fresh = TestClient::new_account(&cell).await;
    let fresh = get(
        &cell,
        &format!("/v1/key-log/accounts/{}", b64(&key(&fresh))),
    )
    .await;
    assert_eq!(fresh.status, StatusCode::NOT_FOUND);
    let ahead = format!("/v1/key-log/accounts/{}?from={}", b64(&key(&ana)), size + 1);
    let ahead = get(&cell, &ahead).await;
    assert_eq!(ahead.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(ahead.json()["code"], "from_ahead_of_log");
    let not_a_key = get(&cell, "/v1/key-log/accounts/ana").await;
    assert_eq!(not_a_key.status, StatusCode::UNPROCESSABLE_ENTITY);
    // A claim carries no proof.
    ana.publish_key_packages(&cell, 1).await;
    let claimed = cell.claim(&ana.invite(&cell).await).await;
    assert_eq!(claimed.status, StatusCode::OK);
    assert!(claimed.json().get("log_proof").is_none());
}

#[tokio::test]
async fn a_take_answers_its_slot_and_proof() {
    let cell = TestCell::start().await;
    let sam = TestClient::new_account(&cell).await;
    let taken = take_handle(&cell, &sam, "sam").await;
    assert_eq!(taken.status, StatusCode::OK);
    let taken = taken.json();
    cell.advance(SETTLE_SECS);
    let vrf_key = pin_vrf_key(&cell, &directory_key(&cell).await).await;
    let slot = taken_slot(&taken, "sam", &vrf_key).unwrap();
    assert_eq!(b64(&slot), taken["slot"]);
    assert_eq!(taken_slot(&taken, "samuel", &vrf_key), None);
    let size = log_size(&cell).await;
    let again = take_handle(&cell, &sam, "sam").await;
    assert_eq!(
        (again.status, again.json()),
        (StatusCode::OK, taken.clone())
    );
    assert_eq!(log_size(&cell).await, size);
    // Another opening: a new binding at the same slot.
    let other = json!({"opening": b64url(&[0x61; 32])});
    let retaken = sam
        .signed(&cell, Method::PUT, "/v1/handles/sam", Some(other))
        .await;
    assert_eq!((retaken.status, retaken.json()), (StatusCode::OK, taken));
    assert_eq!(log_size(&cell).await, size + 1);
    let record = get(&cell, "/v1/handles/sam").await.json();
    assert_eq!(record["log_proof"]["opening"], b64(&[0x61; 32]));
}

#[tokio::test]
async fn a_delete_needs_the_bindings_opening() {
    let cell = TestCell::start().await;
    let sam = TestClient::new_account(&cell).await;
    assert_eq!(take_handle(&cell, &sam, "sam").await.status, StatusCode::OK);
    let size = log_size(&cell).await;
    let short = b64url(&[0x61; 31]);
    let other = b64url(&[0x61; 32]);
    for query in [
        String::new(),
        format!("?opening={short}"),
        format!("?opening={other}"),
    ] {
        let path = format!("/v1/handles/sam{query}");
        let refused = sam.signed(&cell, Method::DELETE, &path, None).await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
        assert_eq!(refused.json()["code"], "opening", "{query}");
    }
    assert_eq!(log_size(&cell).await, size);
    let removed = remove_handle(&cell, &sam, "sam").await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    assert_eq!(log_size(&cell).await, size + 1);
    let not_held = remove_handle(&cell, &sam, "nobody").await;
    assert_eq!(not_held.status, StatusCode::NO_CONTENT);
    assert_eq!(log_size(&cell).await, size + 1);
}

#[tokio::test]
async fn the_account_route_is_logged_by_its_template() {
    let cell = TestCell::start().await;
    let sam = TestClient::new_account(&cell).await;
    assert_eq!(take_handle(&cell, &sam, "sam").await.status, StatusCode::OK);
    cell.advance(SETTLE_SECS);
    let (lines, _guard) = capture();
    let key_text = b64(&key(&sam));
    let found = get(&cell, &format!("/v1/key-log/accounts/{key_text}")).await;
    assert_eq!(found.status, StatusCode::OK);
    let removed = remove_handle(&cell, &sam, "sam").await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    let text = lines.text();
    let routes: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["message"] == "request")
        .map(|line| line["route"].clone())
        .collect();
    assert!(routes.contains(&json!("/v1/key-log/accounts/{identity_key}")));
    assert!(routes.contains(&json!("/v1/handles/{handle}")));
    assert!(!text.contains(&key_text));
    assert!(!text.contains(&b64(&opening_for(&sam, "sam"))));
}

#[tokio::test]
async fn the_leaves_name_no_handle_and_no_key() {
    let cell = TestCell::start().await;
    let handle = "sam_the_named_one";
    let sam = TestClient::new_account(&cell).await;
    let ben = TestClient::new_account(&cell).await;
    assert_eq!(
        take_handle(&cell, &sam, handle).await.status,
        StatusCode::OK
    );
    assert_eq!(
        remove_handle(&cell, &sam, handle).await.status,
        StatusCode::NO_CONTENT
    );
    cell.advance(SETTLE_SECS);
    let page = get(&cell, "/v1/key-log/leaves?start=0").await;
    assert_eq!(page.status, StatusCode::OK);
    let text = String::from_utf8(page.body.to_vec()).unwrap();
    assert_eq!(page.json()["leaves"].as_array().unwrap().len(), 5);
    assert!(!text.contains(handle));
    let opening = opening_for(&sam, handle);
    for secret in [key(&sam), key(&ben), opening] {
        assert!(!text.contains(&b64(&secret)));
        for leaf in page.json()["leaves"].as_array().unwrap() {
            let wire = flare_server::auth::tokens::unb64(leaf.as_str().unwrap()).unwrap();
            assert!(!wire.windows(32).any(|window| window == secret));
        }
    }
}
