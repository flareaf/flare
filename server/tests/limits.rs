//! Rate limits on the routes (ARCHITECTURE.md §6, §7): each limit that is
//! wired refuses past its burst, after the proof and never before it. The
//! limiter itself is `limiter.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use serde_json::Value;
use support::client::{Signing, TestClient, post_json};
use support::group::TestGroup;
use support::{TestCell, TestResponse};

const ACCOUNTS: &str = "/v1/accounts";
const DEVICES: &str = "/v1/devices";
const FORWARDED: &str = "x-forwarded-for";

/// `request`, as the proxy passes it on for a client at `address`.
fn from(mut request: Request<Body>, address: &str) -> Request<Body> {
    let headers = request.headers_mut();
    headers.insert(FORWARDED, address.parse().unwrap());
    request
}

/// A 429, as a problem body.
fn limited(response: &TestResponse) {
    assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
    let problem = "application/problem+json";
    assert_eq!(response.headers[header::CONTENT_TYPE], problem);
    assert_eq!(response.json()["title"], "Too Many Requests");
}

/// A registration of `body` signed by `signer`, from the network of
/// `address`.
async fn create_from(
    cell: &TestCell,
    signer: &TestClient,
    body: &Value,
    address: &str,
) -> TestResponse {
    let (keyid, nonce) = (signer.key_id(), signer.nonce(cell).await);
    let with = Signing {
        keyid: &keyid,
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let bytes = serde_json::to_vec(body).unwrap();
    let request = signer.request(cell, Method::POST, ACCOUNTS, Some(&bytes), &with);
    cell.send(from(request, address)).await
}

/// A new account from the network of `address`.
async fn account_from(cell: &TestCell, address: &str) -> TestResponse {
    let client = TestClient::generate();
    create_from(cell, &client, &client.account_body(), address).await
}

async fn list(cell: &TestCell, client: &TestClient) -> TestResponse {
    client.signed(cell, Method::GET, DEVICES, None).await
}

#[tokio::test]
async fn accounts_per_network_are_ten_at_once() {
    let cell = TestCell::start_limited().await;
    for _ in 0..10 {
        let made = account_from(&cell, "203.0.113.7").await;
        assert_eq!(made.status, StatusCode::CREATED);
    }
    limited(&account_from(&cell, "203.0.113.7").await);
    limited(&account_from(&cell, "203.0.113.200").await);
    let elsewhere = account_from(&cell, "198.51.100.7").await;
    assert_eq!(elsewhere.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_refused_registration_takes_a_token() {
    let cell = TestCell::start_limited().await;
    let network = "203.0.113.7";
    let unsigned = || async {
        let body = TestClient::generate().account_body();
        let request = from(post_json(ACCOUNTS, &body), network);
        cell.send(request).await.status
    };
    // Unsigned, a request does not reach the limit: 401, however many.
    for _ in 0..6 {
        assert_eq!(unsigned().await, StatusCode::UNAUTHORIZED);
    }
    // Signed by a key that is not the credential's, it does, and is
    // refused after it.
    for _ in 0..10 {
        let (owner, other) = (TestClient::generate(), TestClient::generate());
        let forged = create_from(&cell, &other, &owner.account_body(), network).await;
        assert_eq!(forged.status, StatusCode::UNAUTHORIZED);
    }
    limited(&account_from(&cell, network).await);
    assert_eq!(unsigned().await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn challenges_are_limited_per_network() {
    let cell = TestCell::start_limited().await;
    let challenge = |address| {
        let request = Request::post("/v1/auth/challenges").body(Body::empty());
        cell.send(from(request.unwrap(), address))
    };
    for _ in 0..600 {
        let given = challenge("203.0.113.7").await;
        assert_eq!(given.status, StatusCode::CREATED);
    }
    limited(&challenge("203.0.113.7").await);
    let elsewhere = challenge("198.51.100.7").await;
    assert_eq!(elsewhere.status, StatusCode::CREATED);
}

#[tokio::test]
async fn devices_added_are_limited_per_account() {
    let cell = TestCell::start_limited().await;
    let owner = TestClient::new_account(&cell).await;
    let one_more = || async {
        let device = TestClient {
            identity: owner.identity.clone(),
            ..TestClient::generate()
        };
        device.register(&cell, DEVICES, &device.device_body()).await
    };
    for _ in 0..5 {
        assert_eq!(one_more().await.status, StatusCode::CREATED);
    }
    limited(&one_more().await);
    // The refused one stored nothing: the first device and the five.
    let devices = list(&cell, &owner).await.json();
    assert_eq!(devices.as_array().unwrap().len(), 6);
    // The limit is the account's, not the cell's.
    let other = TestClient::new_account(&cell).await;
    other.add_device(&cell).await;

    // One comes back every ten minutes.
    cell.advance(600);
    assert_eq!(one_more().await.status, StatusCode::CREATED);
    limited(&one_more().await);
}

#[tokio::test]
async fn device_requests_are_limited() {
    let cell = TestCell::start_limited().await;
    let client = TestClient::new_account(&cell).await;
    let other = TestClient::new_account(&cell).await;
    for _ in 0..120 {
        assert_eq!(list(&cell, &client).await.status, StatusCode::OK);
    }
    limited(&list(&cell, &client).await);
    assert_eq!(list(&cell, &other).await.status, StatusCode::OK);
}

#[tokio::test]
async fn contact_token_claims_are_limited() {
    let cell = TestCell::start_limited().await;
    let client = TestClient::new_account(&cell).await;
    let token = client.invite(&cell).await;
    for _ in 0..30 {
        assert_eq!(cell.claim(&token).await.status, StatusCode::OK);
    }
    limited(&cell.claim(&token).await);
    // A token that proves nothing is refused as before, and takes nothing.
    let wrong = format!("{token}x");
    assert_eq!(cell.claim(&wrong).await.status, StatusCode::UNAUTHORIZED);
    let other = client.invite(&cell).await;
    assert_eq!(cell.claim(&other).await.status, StatusCode::OK);
}

#[tokio::test]
async fn message_send_is_limited_per_group() {
    let cell = TestCell::start_limited().await;
    let creator = TestClient::new_account(&cell).await;
    let group = TestGroup::create(&cell, &creator).await;
    let send = |group: &TestGroup, key: String| {
        let path = format!("/v1/groups/{}/messages", group.group_id);
        let request = Request::post(path)
            .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
            .header("idempotency-key", key);
        cell.send(request.body(Body::from("message")).unwrap())
    };
    for sent in 0..120 {
        let response = send(&group, format!("key-{sent}")).await;
        assert_eq!(response.status, StatusCode::ACCEPTED);
    }
    limited(&send(&group, "one-more".to_owned()).await);
    let other = TestGroup::create(&cell, &creator).await;
    let response = send(&other, "key".to_owned()).await;
    assert_eq!(response.status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn limited_request_recovers_when_the_clock_moves() {
    let cell = TestCell::start_limited().await;
    let network = "203.0.113.7";
    for _ in 0..10 {
        let made = account_from(&cell, network).await;
        assert_eq!(made.status, StatusCode::CREATED);
    }
    let client = TestClient::generate();
    let body = client.account_body();
    limited(&create_from(&cell, &client, &body, network).await);
    // A minute gives the network one back: the same account, signed again
    // with a fresh nonce at the new time, is made.
    cell.advance(60);
    let made = create_from(&cell, &client, &body, network).await;
    assert_eq!(made.status, StatusCode::CREATED);
}
