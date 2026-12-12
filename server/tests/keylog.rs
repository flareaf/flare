//! The key-transparency log (docs/guidelines/keys.md K5, K6): RFC 6962
//! proofs that verify for every size and fail for a wrong leaf or a forked
//! log, the same proofs from the stored subtrees, the key leaf first and a
//! leaf for each new account and no other, which a head covers once it has
//! settled, and a head the cell key signs.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ed25519_dalek::{Signature, VerifyingKey};
use flare_server::auth::tokens::{b64, sha256, unb64};
use flare_server::keylog::leaf::{Leaf, account_input, slot_of};
use flare_server::keylog::log;
use flare_server::keylog::tree::{self, Hash};
use serde_json::Value;
use support::client::TestClient;
use support::{TestCell, TestResponse};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// Account leaves of `n` distinct identity keys.
fn leaves(n: u8) -> Vec<Hash> {
    (1..=n)
        .map(|i| Leaf::account([i; 32], [i; 32], [i; 32]).hash())
        .collect()
}

fn hash(text: &Value) -> Hash {
    unb64(text.as_str().unwrap()).unwrap().try_into().unwrap()
}

fn hashes(list: &Value) -> Vec<Hash> {
    list.as_array().unwrap().iter().map(hash).collect()
}

async fn get(cell: &TestCell, path: &str) -> TestResponse {
    let request = Request::get(path).header("host", "cell.test");
    cell.send(request.body(Body::empty()).unwrap()).await
}

/// The head once every leaf so far has settled.
async fn head(cell: &TestCell, from: Option<u64>) -> Value {
    cell.advance(log::SETTLE_SECS);
    let path = from.map_or("/v1/key-log/head".to_owned(), |from| {
        format!("/v1/key-log/head?from={from}")
    });
    let response = get(cell, &path).await;
    assert_eq!(response.status, StatusCode::OK);
    response.json()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

/// Certificate Transparency's reference cases for RFC 6962: the roots of
/// the first 1 to 8 of these leaves.
#[test]
fn roots_match_certificate_transparency() {
    let inputs = [
        "",
        "00",
        "10",
        "2021",
        "3031",
        "40414243",
        "5051525354555657",
        "606162636465666768696a6b6c6d6e6f",
    ];
    let roots = [
        "6e340b9cffb37a989ca544e6bb780a2c78901d3fb33738768511a30617afa01d",
        "fac54203e7cc696cf0dfcb42c92a1d9dbaf70ad9e621f4bd8d98662f00e3c125",
        "aeb6bcfe274b70a14fb067a5e5578264db0fa9b51af5e0ba159158f329e06e77",
        "d37ee418976dd95753c1c73862b9398fa2a2cf9b4ff0fdfe8b30cd95209614b7",
        "4e3bbb1f7b478dcfe71fb631631519a3bca12c9aefca1612bfce4c13a86264d4",
        "76e67dadbcdf1e10e1b74ddc608abd2f98dfb16fbce75277b5232a127f2087ef",
        "ddb89be403809e325750d3d263cd78929c2942b7942a34b77e122c9594a74c8c",
        "5dc9da79a70659a9ad559cb701ded9a2ab9d823aad2f4960cfe370eff4604328",
    ];
    let leaves: Vec<Hash> = inputs.iter().map(|i| tree::leaf_hash(&unhex(i))).collect();
    for (n, root) in roots.iter().enumerate() {
        assert_eq!(tree::root(&leaves[..=n]).to_vec(), unhex(root), "{n}");
    }
}

#[test]
fn inclusion_verifies_for_sizes_1_to_17() {
    for size in 1..=17u8 {
        let all = leaves(size);
        let root = tree::root(&all);
        for (index, leaf) in all.iter().enumerate() {
            let path = tree::inclusion(index, &all).unwrap();
            let (index, size) = (index as u64, u64::from(size));
            assert!(tree::verify_inclusion(index, size, leaf, &path, &root));
        }
    }
}

#[test]
fn inclusion_rejects_a_wrong_leaf() {
    let all = leaves(7);
    let root = tree::root(&all);
    let path = tree::inclusion(2, &all).unwrap();
    assert!(!tree::verify_inclusion(2, 7, &all[3], &path, &root));
    assert!(!tree::verify_inclusion(3, 7, &all[2], &path, &root));
    assert!(!tree::verify_inclusion(2, 3, &all[2], &path, &root));
    let mut bent = path.clone();
    bent[0][0] ^= 1;
    assert!(!tree::verify_inclusion(2, 7, &all[2], &bent, &root));
}

#[test]
fn inclusion_out_of_range_is_none() {
    assert_eq!(tree::inclusion(0, &[]), None);
    assert_eq!(tree::inclusion(3, &leaves(3)), None);
    assert!(!tree::verify_inclusion(
        3,
        3,
        &leaves(3)[0],
        &[],
        &tree::root(&leaves(3))
    ));
}

#[test]
fn consistency_verifies_between_all_sizes_up_to_17() {
    let all = leaves(17);
    for second in 0..=all.len() {
        let later = &all[..second];
        let second_root = tree::root(later);
        for first in 0..=second {
            let first_root = tree::root(&all[..first]);
            let proof = tree::consistency(first, later).unwrap();
            let (a, b) = (first as u64, second as u64);
            assert!(
                tree::verify_consistency(a, b, &first_root, &second_root, &proof),
                "{first} to {second}"
            );
        }
    }
    assert_eq!(tree::consistency(18, &all), None);
}

#[test]
fn consistency_rejects_a_forked_log() {
    let all = leaves(7);
    let proof = tree::consistency(3, &all).unwrap();
    let mut forked = all[..3].to_vec();
    forked[0] = tree::leaf_hash(b"another first leaf");
    let (forked_root, root) = (tree::root(&forked), tree::root(&all));
    assert!(tree::verify_consistency(
        3,
        7,
        &tree::root(&all[..3]),
        &root,
        &proof
    ));
    assert!(!tree::verify_consistency(3, 7, &forked_root, &root, &proof));
    // An empty log is consistent only with an empty log, or with a larger
    // one through an empty proof.
    let empty = tree::root(&[]);
    assert!(tree::verify_consistency(0, 0, &empty, &empty, &[]));
    assert!(!tree::verify_consistency(0, 0, &empty, &root, &[]));
    assert!(tree::verify_consistency(0, 7, &empty, &root, &[]));
    assert!(!tree::verify_consistency(0, 7, &root, &root, &[]));
}

/// The key leaf, the log's first.
fn key_leaf(cell: &TestCell) -> Hash {
    Leaf::key(&cell.state.vrf.as_ref().unwrap().public()).hash()
}

#[tokio::test]
async fn a_new_logs_head_holds_the_key_leaf_alone() {
    let cell = TestCell::start().await;
    let head = head(&cell, None).await;
    assert_eq!(head["size"], 1);
    assert_eq!(hash(&head["root"]), key_leaf(&cell));
    assert_ne!(hash(&head["root"]), sha256(&[]));
    assert_eq!(head["consistency"], serde_json::json!([]));
}

#[tokio::test]
async fn from_ahead_of_the_log_is_422() {
    let cell = TestCell::start().await;
    TestClient::new_account(&cell).await;
    cell.advance(log::SETTLE_SECS);
    let ahead = get(&cell, "/v1/key-log/head?from=3").await;
    assert_eq!(ahead.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(ahead.json()["detail"], "from is ahead of the log");
}

#[tokio::test]
async fn a_leaf_enters_the_head_after_it_settles() {
    let cell = TestCell::start().await;
    TestClient::new_account(&cell).await;
    let size = |head: TestResponse| head.json()["size"].as_u64().unwrap();
    assert_eq!(size(get(&cell, "/v1/key-log/head").await), 0);
    cell.advance(log::SETTLE_SECS - 1);
    assert_eq!(size(get(&cell, "/v1/key-log/head").await), 0);
    cell.advance(1);
    assert_eq!(size(get(&cell, "/v1/key-log/head").await), 2);
}

/// The account leaf of `client`, rebuilt from its proof, once settled.
async fn account_leaf(cell: &TestCell, client: &TestClient) -> Hash {
    let key = client.identity.verifying_key().to_bytes();
    let proof = get(cell, &format!("/v1/key-log/accounts/{}", b64(&key))).await;
    let opening = unb64(proof.json()["opening"].as_str().unwrap()).unwrap();
    let vrf = cell.state.vrf.as_ref().unwrap();
    let (_, output) = vrf.prove(&account_input(&key)).unwrap();
    Leaf::account(slot_of(&output), opening.try_into().unwrap(), key).hash()
}

#[tokio::test]
async fn account_creation_appends_a_leaf() {
    let cell = TestCell::start().await;
    let clients = [
        TestClient::new_account(&cell).await,
        TestClient::new_account(&cell).await,
    ];
    let head = head(&cell, None).await;
    assert_eq!(head["size"], 3);
    let mut leaves = vec![key_leaf(&cell)];
    for client in &clients {
        leaves.push(account_leaf(&cell, client).await);
    }
    assert_eq!(hash(&head["root"]), tree::root(&leaves));
}

#[tokio::test]
async fn stored_proofs_match_the_tree_for_every_size() {
    let cell = TestCell::start().await;
    let mut clients = Vec::new();
    for _ in 0..9 {
        clients.push(TestClient::new_account(&cell).await);
    }
    cell.advance(log::SETTLE_SECS);
    let mut leaves = vec![key_leaf(&cell)];
    for client in &clients {
        leaves.push(account_leaf(&cell, client).await);
    }
    for from in 0..=10 {
        let head = head(&cell, Some(from)).await;
        assert_eq!(hash(&head["root"]), tree::root(&leaves));
        let expected = tree::consistency(from as usize, &leaves).unwrap();
        assert_eq!(hashes(&head["consistency"]), expected, "from {from}");
    }
}

#[tokio::test]
async fn only_a_new_account_appends() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    assert_eq!(head(&cell, None).await["size"], 2);
    // The same identity key with another device key is refused.
    let other = TestClient {
        identity: client.identity.clone(),
        ..TestClient::generate()
    };
    let refused = other
        .register(&cell, "/v1/accounts", &other.account_body())
        .await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    // Another device of the account, and the first registration again.
    client.add_device(&cell).await;
    let again = client
        .register(&cell, "/v1/accounts", &client.account_body())
        .await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(head(&cell, None).await["size"], 2);
}

#[tokio::test]
async fn head_signature_verifies_with_the_cell_key() {
    let cell = TestCell::start().await;
    TestClient::new_account(&cell).await;
    let info = get(&cell, "/v1/cell").await.json();
    let key: [u8; 32] = unb64(info["public_key"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let key = VerifyingKey::from_bytes(&key).unwrap();
    let head = head(&cell, None).await;
    let as_of = OffsetDateTime::parse(head["as_of"].as_str().unwrap(), &Rfc3339).unwrap();
    assert_eq!(
        as_of.unix_timestamp(),
        cell.state.clock.unix() - log::SETTLE_SECS
    );
    let size = head["size"].as_u64().unwrap();
    let seconds = u64::try_from(as_of.unix_timestamp()).unwrap();
    let message = log::head_message(size, &hash(&head["root"]), seconds);
    let signature: [u8; 64] = unb64(head["signature"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    key.verify_strict(&message, &Signature::from_bytes(&signature))
        .unwrap();
}

#[tokio::test]
async fn head_with_from_returns_a_consistency_proof() {
    let cell = TestCell::start().await;
    for _ in 0..3 {
        TestClient::new_account(&cell).await;
    }
    let earlier = head(&cell, None).await;
    for _ in 0..4 {
        TestClient::new_account(&cell).await;
    }
    let later = head(&cell, Some(4)).await;
    assert_eq!(later["size"], 8);
    let proof = hashes(&later["consistency"]);
    assert!(!proof.is_empty());
    let (first_root, second_root) = (hash(&earlier["root"]), hash(&later["root"]));
    assert!(tree::verify_consistency(
        4,
        8,
        &first_root,
        &second_root,
        &proof
    ));
}
