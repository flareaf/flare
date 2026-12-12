//! Request signatures and challenge nonces on a cell
//! (docs/guidelines/keys.md K1, K4): what `check_signed` accepts, what the
//! digest layer lets through, how long a nonce lasts, and that it signs one
//! request.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use flare_server::MAX_BODY;
use flare_server::auth::signature;
use flare_server::auth::tokens::{b64, random, unb64};
use flare_server::auth::{check_signed, signed_target};
use flare_server::error::ApiError;
use flare_server::refusal;
use support::client::{Signing, TestClient};
use support::{START, TestCell};

const KEYID: &str = "device@cell.test";
const CHALLENGES: &str = "/v1/auth/challenges";
/// The one answer to every signature that does not pass.
const REFUSED: Result<(), ApiError> = Err(ApiError::Unauthorized(refusal::SIGNATURE));

/// What `check_signed` says of a request `client` signed as `keyid`, when
/// the key found for that id is `key`.
async fn check_with(
    cell: &TestCell,
    client: &TestClient,
    with: &Signing<'_>,
    key: &[u8; 32],
) -> Result<(), ApiError> {
    let request = client.request(cell, Method::GET, "/v1/devices", None, with);
    let uri = signed_target(&cell.state, request.headers(), request.uri()).unwrap();
    let signed = signature::parse(request.method(), &uri, request.headers());
    check_signed(&cell.state, &signed.unwrap(), key).await
}

/// The same, for the client's own device key under `KEYID`.
async fn check(
    cell: &TestCell,
    client: &TestClient,
    nonce: &str,
    created: i64,
) -> Result<(), ApiError> {
    let with = Signing {
        keyid: KEYID,
        nonce,
        created,
    };
    check_with(cell, client, &with, &client.device_key()).await
}

/// A signed POST of `body` to the challenge operation, which reads no body:
/// what answers is the digest layer or, past it, 201.
fn post(cell: &TestCell, client: &TestClient, nonce: &str, body: &[u8]) -> Request<Body> {
    let with = Signing {
        keyid: KEYID,
        nonce,
        created: START,
    };
    client.request(cell, Method::POST, CHALLENGES, Some(body), &with)
}

#[tokio::test]
async fn challenge_returns_a_fresh_nonce() {
    let cell = TestCell::start().await;
    let ask = || Request::post(CHALLENGES).body(Body::empty()).unwrap();
    let first = cell.send(ask()).await;
    assert_eq!(first.status, StatusCode::CREATED);
    let first = first.json();
    assert_eq!(unb64(first["nonce"].as_str().unwrap()).unwrap().len(), 32);
    assert_eq!(first["expires_at"], "2026-01-01T00:05:00Z");
    let second = cell.send(ask()).await.json();
    assert_ne!(first["nonce"], second["nonce"]);
}

#[tokio::test]
async fn a_signed_request_is_accepted() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    let nonce = client.nonce(&cell).await;
    assert_eq!(check(&cell, &client, &nonce, START).await, Ok(()));
}

#[tokio::test]
async fn a_refused_signature_does_not_take_the_nonce() {
    let cell = TestCell::start().await;
    let (client, other) = (TestClient::generate(), TestClient::generate());
    let nonce = client.nonce(&cell).await;
    // Someone else signs as another id with the client's nonce; the key
    // found for that id is not theirs.
    let theirs = Signing {
        keyid: "other@cell.test",
        nonce: &nonce,
        created: START,
    };
    let forged = check_with(&cell, &other, &theirs, &client.device_key()).await;
    assert_eq!(forged, REFUSED);
    // Had that bound the nonce to `other@cell.test`, this would be refused.
    assert_eq!(check(&cell, &client, &nonce, START).await, Ok(()));
}

#[tokio::test]
async fn a_tampered_body_is_refused() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    let nonce = client.nonce(&cell).await;
    let (parts, _) = post(&cell, &client, &nonce, br#"{"amount":1}"#).into_parts();
    let tampered = Request::from_parts(parts, Body::from(r#"{"amount":2}"#));
    let response = cell.send(tampered).await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    assert_eq!(response.json()["detail"], "digest");

    let intact = post(&cell, &client, &nonce, br#"{"amount":1}"#);
    assert_eq!(cell.send(intact).await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn an_oversize_signed_body_is_413() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    let nonce = client.nonce(&cell).await;
    let largest = post(&cell, &client, &nonce, &vec![b'a'; MAX_BODY]);
    assert_eq!(cell.send(largest).await.status, StatusCode::CREATED);
    let over = post(&cell, &client, &nonce, &vec![b'a'; MAX_BODY + 1]);
    assert_eq!(cell.send(over).await.status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn a_stale_created_is_refused() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    let nonce = client.nonce(&cell).await;
    // A refused signature spends nothing: the same nonce is tried again.
    assert_eq!(check(&cell, &client, &nonce, START - 61).await, REFUSED);
    assert_eq!(check(&cell, &client, &nonce, START + 61).await, REFUSED);
    assert_eq!(check(&cell, &client, &nonce, START - 60).await, Ok(()));
    let nonce = client.nonce(&cell).await;
    assert_eq!(check(&cell, &client, &nonce, START + 60).await, Ok(()));
}

#[tokio::test]
async fn an_expired_nonce_is_refused() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    let (first, second) = (client.nonce(&cell).await, client.nonce(&cell).await);
    cell.advance(299);
    assert_eq!(check(&cell, &client, &first, START + 299).await, Ok(()));
    cell.advance(1);
    assert_eq!(check(&cell, &client, &second, START + 300).await, REFUSED);
    cell.advance(1);
    assert_eq!(check(&cell, &client, &second, START + 301).await, REFUSED);
}

#[tokio::test]
async fn an_unknown_nonce_is_refused() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    let made_up = b64(&random::<32>());
    assert_eq!(check(&cell, &client, &made_up, START).await, REFUSED);
}

#[tokio::test]
async fn challenge_expire_removes_only_ended_nonces() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    let old = client.nonce(&cell).await;
    cell.advance(200);
    let new = client.nonce(&cell).await;
    cell.advance(100);

    let now = cell.clock.unix();
    assert_eq!(cell.state.store.challenge_expire(now).await.unwrap(), 1);
    assert_eq!(cell.state.store.challenge_expire(now).await.unwrap(), 0);
    assert_eq!(check(&cell, &client, &new, now).await, Ok(()));
    assert_eq!(check(&cell, &client, &old, now).await, REFUSED);
}

#[tokio::test]
async fn a_nonce_signs_one_request() {
    let cell = TestCell::start().await;
    let client = TestClient::generate();
    let nonce = client.nonce(&cell).await;
    assert_eq!(check(&cell, &client, &nonce, START).await, Ok(()));
    assert_eq!(check(&cell, &client, &nonce, START + 1).await, REFUSED);
}

#[tokio::test]
async fn a_used_nonce_is_refused_to_another_key() {
    let cell = TestCell::start().await;
    let (client, other) = (TestClient::generate(), TestClient::generate());
    let nonce = client.nonce(&cell).await;
    assert_eq!(check(&cell, &client, &nonce, START).await, Ok(()));
    // Their signature is good; the nonce is gone.
    let theirs = Signing {
        keyid: "other@cell.test",
        nonce: &nonce,
        created: START,
    };
    let reused = check_with(&cell, &other, &theirs, &other.device_key()).await;
    assert_eq!(reused, REFUSED);
}

#[tokio::test]
async fn an_unsigned_body_passes_the_digest_layer() {
    let cell = TestCell::start().await;
    let request = Request::post(CHALLENGES).body(Body::from("no digest, no signature"));
    assert_eq!(
        cell.send(request.unwrap()).await.status,
        StatusCode::CREATED
    );
}
