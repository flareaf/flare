//! The next nonce (docs/guidelines/keys.md K1): a nonce signs one request,
//! and the answer to a request a device signature proved carries the
//! device's next one in `Flare-Nonce`, for that device alone.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use flare_server::auth::tokens::unb64;
use serde_json::json;
use support::client::{Signing, TestClient};
use support::{TestCell, TestResponse};

const DEVICES: &str = "/v1/devices";

/// `client`'s list of its account's devices, signed with `nonce`.
async fn list_with(cell: &TestCell, client: &TestClient, nonce: &str) -> TestResponse {
    let with = Signing {
        keyid: client.id(),
        nonce,
        created: cell.clock.unix(),
    };
    let request = client.request(cell, Method::GET, DEVICES, None, &with);
    cell.send(request).await
}

/// The nonce an answer carries.
fn next(response: &TestResponse) -> Option<String> {
    let value = response.headers.get("flare-nonce")?;
    Some(value.to_str().unwrap().to_owned())
}

#[tokio::test]
async fn a_nonce_signs_one_request() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let nonce = client.nonce(&cell).await;
    assert_eq!(
        list_with(&cell, &client, &nonce).await.status,
        StatusCode::OK
    );
    // The same request again, as someone who read it off the wire sends it.
    let again = list_with(&cell, &client, &nonce).await;
    assert_eq!(again.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_proved_answer_carries_the_next_nonce() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let listed = client.signed(&cell, Method::GET, DEVICES, None).await;
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(unb64(&next(&listed).unwrap()).unwrap().len(), 32);
    // A refusal of a request the signature proved carries one too.
    let other = client.add_device(&cell).await;
    let path = format!("/v1/devices/{}/key-packages", other.id());
    let body = json!({"key_packages": []});
    let refused = client.signed(&cell, Method::PUT, &path, Some(body)).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert!(next(&refused).is_some());
}

#[tokio::test]
async fn the_next_nonce_signs_the_next_request() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let first = next(&client.signed(&cell, Method::GET, DEVICES, None).await).unwrap();
    let listed = list_with(&cell, &client, &first).await;
    assert_eq!(listed.status, StatusCode::OK);
    let second = next(&listed).unwrap();
    assert_ne!(second, first);
    assert_eq!(
        list_with(&cell, &client, &second).await.status,
        StatusCode::OK
    );
    let reused = list_with(&cell, &client, &first).await;
    assert_eq!(reused.status, StatusCode::UNAUTHORIZED);
    // It lasts as long as a challenge's nonce.
    let third = next(&client.signed(&cell, Method::GET, DEVICES, None).await).unwrap();
    cell.advance(300);
    let ended = list_with(&cell, &client, &third).await;
    assert_eq!(ended.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_next_nonce_is_refused_to_another_device() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let other = client.add_device(&cell).await;
    let nonce = next(&client.signed(&cell, Method::GET, DEVICES, None).await).unwrap();
    let theirs = list_with(&cell, &other, &nonce).await;
    assert_eq!(theirs.status, StatusCode::UNAUTHORIZED);
    assert_eq!(next(&theirs), None);
    // Refused to them, it is still the device's own.
    assert_eq!(
        list_with(&cell, &client, &nonce).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn an_answer_no_device_proved_carries_none() {
    let cell = TestCell::start().await;
    let request = Request::get("/v1/cell").header("host", "cell.test");
    let unsigned = cell.send(request.body(Body::empty()).unwrap()).await;
    assert_eq!(unsigned.status, StatusCode::OK);
    assert_eq!(next(&unsigned), None);
}

#[tokio::test]
async fn a_registration_answers_with_the_devices_first_nonce() {
    let cell = TestCell::start().await;
    let mut client = TestClient::generate();
    let registered = client
        .register(&cell, "/v1/accounts", &client.account_body())
        .await;
    assert_eq!(registered.status, StatusCode::CREATED);
    client.device_id = Some(registered.json()["device_id"].as_str().unwrap().to_owned());
    let first = next(&registered).unwrap();
    assert_eq!(
        list_with(&cell, &client, &first).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_stream_and_an_extractors_refusal_carry_the_next_nonce() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let drained = client
        .signed(&cell, Method::GET, "/v1/mailbox?follow=false", None)
        .await;
    assert_eq!(drained.status, StatusCode::OK);
    assert!(next(&drained).is_some());
    // A body the handler's `Json` cannot take: refused after the device
    // proved itself.
    let body = json!({"through": 1});
    let refused = client
        .signed(&cell, Method::POST, "/v1/mailbox/acks", Some(body))
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(next(&refused).is_some());
}
