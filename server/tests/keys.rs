//! Key packages on a cell (docs/guidelines/keys.md K3; ARCHITECTURE.md D4):
//! a key package is handed out once, the last-resort one stays, and a
//! device claims its own account's by signing. `contact.rs` has the tokens.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use flare_server::auth::tokens::b64;
use serde_json::{Value, json};
use support::TestCell;
use support::client::{TestClient, random_bytes};

const CLAIM: &str = "/v1/key-packages/claim";

/// The key packages a claim with `token` gets, or the status that refused
/// it.
async fn claim(cell: &TestCell, token: &str) -> Result<Vec<Vec<u8>>, StatusCode> {
    cell.claim(token).await.key_packages()
}

/// Publishes a body the test wrote, for the device in the path.
async fn publish(cell: &TestCell, client: &TestClient, device_id: &str, body: Value) -> StatusCode {
    let path = format!("/v1/devices/{device_id}/key-packages");
    let response = client.signed(cell, Method::PUT, &path, Some(body)).await;
    response.status
}

fn identity_key(client: &TestClient) -> String {
    b64(client.identity.verifying_key().as_bytes())
}

#[tokio::test]
async fn claim_returns_one_package_per_device() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    let ours = first.publish_key_packages(&cell, 3).await;
    let theirs = second.publish_key_packages(&cell, 3).await;
    let token = first.invite(&cell).await;

    let response = cell.claim(&token).await;
    assert_eq!(response.status, StatusCode::OK);
    let keys = response.json();
    assert_eq!(keys["identity_key"], identity_key(&first));
    assert!(keys.get("log_proof").is_none());
    // The oldest package of each device, devices in the order they joined.
    let expected = vec![ours[0].clone(), theirs[0].clone()];
    assert_eq!(response.key_packages(), Ok(expected));
}

#[tokio::test]
async fn a_package_is_handed_out_once() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let packages = client.publish_key_packages(&cell, 3).await;
    let token = client.invite(&cell).await;
    for package in packages {
        assert_eq!(claim(&cell, &token).await, Ok(vec![package]));
    }
    assert_eq!(claim(&cell, &token).await, Ok(Vec::new()));
}

#[tokio::test]
async fn last_resort_is_returned_and_kept() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let (ordinary, last) = (random_bytes(64), random_bytes(64));
    let body = json!({"key_packages": [b64(&ordinary)], "last_resort": b64(&last)});
    let stored = publish(&cell, &client, client.id(), body).await;
    assert_eq!(stored, StatusCode::OK);
    let token = client.invite(&cell).await;
    assert_eq!(claim(&cell, &token).await, Ok(vec![ordinary]));
    for _ in 0..2 {
        assert_eq!(claim(&cell, &token).await, Ok(vec![last.clone()]));
    }
}

#[tokio::test]
async fn a_device_with_no_packages_is_skipped() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    let theirs = second.publish_key_packages(&cell, 1).await;
    let token = first.invite(&cell).await;
    assert_eq!(claim(&cell, &token).await, Ok(theirs));
    assert_eq!(claim(&cell, &token).await, Ok(Vec::new()));
}

#[tokio::test]
async fn a_new_last_resort_replaces_the_old_one() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let token = client.invite(&cell).await;
    let (old, new) = (random_bytes(64), random_bytes(64));
    for last in [&old, &new] {
        let body = json!({"key_packages": [], "last_resort": b64(last)});
        let stored = publish(&cell, &client, client.id(), body).await;
        assert_eq!(stored, StatusCode::OK);
        assert_eq!(claim(&cell, &token).await, Ok(vec![last.clone()]));
    }
    assert_eq!(claim(&cell, &token).await, Ok(vec![new]));
}

#[tokio::test]
async fn a_package_handed_out_can_become_the_last_resort() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let token = client.invite(&cell).await;
    let package = client.publish_key_packages(&cell, 1).await.remove(0);
    assert_eq!(claim(&cell, &token).await, Ok(vec![package.clone()]));
    assert_eq!(claim(&cell, &token).await, Ok(Vec::new()));
    // The server dropped its bytes when it handed it out. Named the last
    // resort, it is whole again and stays.
    let body = json!({"key_packages": [], "last_resort": b64(&package)});
    let stored = publish(&cell, &client, client.id(), body).await;
    assert_eq!(stored, StatusCode::OK);
    for _ in 0..2 {
        assert_eq!(claim(&cell, &token).await, Ok(vec![package.clone()]));
    }
}

#[tokio::test]
async fn a_last_resort_never_takes_another_devices_package() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    let theirs = second.publish_key_packages(&cell, 1).await;
    // The first device names the second's package as its own last resort.
    let body = json!({"key_packages": [], "last_resort": b64(&theirs[0])});
    let stored = publish(&cell, &first, first.id(), body).await;
    assert_eq!(stored, StatusCode::OK);
    // It is still the second's, handed out once, and the first has none.
    let token = first.invite(&cell).await;
    assert_eq!(claim(&cell, &token).await, Ok(theirs));
    assert_eq!(claim(&cell, &token).await, Ok(Vec::new()));
}

#[tokio::test]
async fn an_upload_is_bounded_in_number_and_size() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let texts =
        |n: usize, len: usize| -> Vec<String> { (0..n).map(|_| b64(&random_bytes(len))).collect() };
    const MOST: usize = 16 * 1024;
    let cases = [
        (json!({"key_packages": texts(100, 8)}), 200),
        (json!({"key_packages": texts(101, 8)}), 422),
        (json!({"key_packages": texts(1, MOST)}), 200),
        (json!({"key_packages": texts(1, MOST + 1)}), 413),
        (
            json!({"key_packages": [], "last_resort": texts(1, MOST + 1)[0]}),
            413,
        ),
    ];
    for (body, status) in cases {
        let answered = publish(&cell, &client, client.id(), body).await;
        assert_eq!(answered.as_u16(), status);
    }
}

#[tokio::test]
async fn a_device_has_500_packages_waiting_at_most() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    for _ in 0..5 {
        client.publish_key_packages(&cell, 100).await;
    }
    let one = || json!({"key_packages": [b64(&random_bytes(64))]});
    let full = publish(&cell, &client, client.id(), one()).await;
    assert_eq!(full, StatusCode::CONFLICT);
    // One handed out makes room for one.
    let token = client.invite(&cell).await;
    let claimed = claim(&cell, &token).await;
    assert_eq!(claimed.map(|keys| keys.len()), Ok(1));
    let room = publish(&cell, &client, client.id(), one()).await;
    assert_eq!(room, StatusCode::OK);
    let full = publish(&cell, &client, client.id(), one()).await;
    assert_eq!(full, StatusCode::CONFLICT);
}

#[tokio::test]
async fn publishing_the_same_package_twice_keeps_one() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let token = client.invite(&cell).await;
    let package = random_bytes(64);
    let body = || json!({"key_packages": [b64(&package), b64(&package)]});
    for _ in 0..2 {
        let stored = publish(&cell, &client, client.id(), body()).await;
        assert_eq!(stored, StatusCode::OK);
    }
    assert_eq!(claim(&cell, &token).await, Ok(vec![package.clone()]));
    // Published again after it was handed out, it is not handed out again.
    let stored = publish(&cell, &client, client.id(), body()).await;
    assert_eq!(stored, StatusCode::OK);
    assert_eq!(claim(&cell, &token).await, Ok(Vec::new()));
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_claims_never_share_a_package() {
    let cell = Arc::new(TestCell::start().await);
    let client = TestClient::new_account(&cell).await;
    let mut published = client.publish_key_packages(&cell, 20).await;
    let token = client.invite(&cell).await;
    let claims: Vec<_> = (0..20)
        .map(|_| {
            let (cell, token) = (cell.clone(), token.clone());
            tokio::spawn(async move { claim(&cell, &token).await })
        })
        .collect();
    let mut handed_out = Vec::new();
    for claim in claims {
        handed_out.extend(claim.await.unwrap().unwrap());
    }
    // Twenty claims, twenty packages, each of them once.
    handed_out.sort();
    published.sort();
    assert_eq!(handed_out, published);
}

#[tokio::test]
async fn publish_for_another_device_is_403() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    let stranger = TestClient::new_account(&cell).await;
    for device_id in [second.id(), stranger.id(), "laptop"] {
        let body = json!({"key_packages": [b64(&random_bytes(64))]});
        let refused = publish(&cell, &first, device_id, body).await;
        assert_eq!(refused, StatusCode::FORBIDDEN);
    }
    // Nothing was stored for anyone.
    for owner in [&first, &stranger] {
        let token = owner.invite(&cell).await;
        assert_eq!(claim(&cell, &token).await, Ok(Vec::new()));
    }
}

#[tokio::test]
async fn a_malformed_package_is_422() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let good = b64(&random_bytes(64));
    let bodies = [
        json!({"key_packages": ["not base64url!"]}),
        json!({"key_packages": [""]}),
        json!({"key_packages": [good], "last_resort": ""}),
    ];
    for body in bodies {
        let refused = publish(&cell, &client, client.id(), body).await;
        assert_eq!(refused, StatusCode::UNPROCESSABLE_ENTITY);
    }
    // A refused upload stores none of its packages.
    let token = client.invite(&cell).await;
    assert_eq!(claim(&cell, &token).await, Ok(Vec::new()));
}

#[tokio::test]
async fn account_creation_stores_its_key_packages() {
    let cell = TestCell::start().await;
    let mut first = TestClient::generate();
    let ours = random_bytes(64);
    let mut body = first.account_body();
    body["device"]["key_packages"] = json!([b64(&ours)]);
    let created = first.register(&cell, "/v1/accounts", &body).await;
    assert_eq!(created.status, StatusCode::CREATED);
    first.device_id = Some(created.json()["device_id"].as_str().unwrap().to_owned());

    // A device that joins later brings its own the same way.
    let second = TestClient {
        identity: first.identity.clone(),
        ..TestClient::generate()
    };
    let theirs = random_bytes(64);
    let mut body = second.device_body();
    body["key_packages"] = json!([b64(&theirs)]);
    let added = second.register(&cell, "/v1/devices", &body).await;
    assert_eq!(added.status, StatusCode::CREATED);

    let token = first.invite(&cell).await;
    assert_eq!(claim(&cell, &token).await, Ok(vec![ours, theirs]));
}

#[tokio::test]
async fn removing_a_device_deletes_its_packages() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    let ours = first.publish_key_packages(&cell, 2).await;
    second.publish_key_packages(&cell, 2).await;
    let token = first.invite(&cell).await;

    let path = format!("/v1/devices/{}", second.id());
    let removed = first.signed(&cell, Method::DELETE, &path, None).await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    assert_eq!(claim(&cell, &token).await, Ok(vec![ours[0].clone()]));
}

#[tokio::test]
async fn own_claim_returns_the_other_devices_only() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    let third = first.add_device(&cell).await;
    let a = first.publish_key_packages(&cell, 2).await;
    let b = second.publish_key_packages(&cell, 2).await;
    let c = third.publish_key_packages(&cell, 2).await;

    let response = first.signed(&cell, Method::POST, CLAIM, None).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.json()["identity_key"], identity_key(&first));
    assert_eq!(
        response.key_packages(),
        Ok(vec![b[0].clone(), c[0].clone()])
    );

    // Those two are marked: a claim by token gets the next of each.
    let token = first.invite(&cell).await;
    let next = vec![a[0].clone(), b[1].clone(), c[1].clone()];
    assert_eq!(claim(&cell, &token).await, Ok(next));
}

#[tokio::test]
async fn own_claim_by_an_agent_is_403() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let packages = sponsor.publish_key_packages(&cell, 1).await;
    let agent = sponsor.store_agent(&cell, None).await;
    let response = agent.signed(&cell, Method::POST, CLAIM, None).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    // The refusal took nothing.
    let token = sponsor.invite(&cell).await;
    assert_eq!(claim(&cell, &token).await, Ok(packages));
}

#[tokio::test]
async fn claim_with_neither_token_nor_signature_is_401() {
    let cell = TestCell::start().await;
    let request = Request::post(CLAIM).body(Body::empty()).unwrap();
    let response = cell.send(request).await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    assert_eq!(response.json()["detail"], "signature");
}
