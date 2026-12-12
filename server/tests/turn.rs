//! TURN credentials (docs/guidelines/delivery.md D14; ARCHITECTURE.md §7):
//! minted from the relay provider for a person's device, good for an hour,
//! a bounded number per account that a failed mint does not spend, with
//! nothing that names the device sent to the provider, only STUN and TURN
//! URLs passed on, and a failing provider named `turn` in the monitor. The
//! provider is the loopback stub.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::net::SocketAddr;

use axum::body::Body;
use axum::http::{Method, StatusCode, header};
use serde_json::{Value, json};
use support::client::{TestClient, b64url};
use support::port::Reserved;
use support::push_stub::{PushStub, TURN_KEY_ID, TURN_TOKEN, ice_servers, turn_settings};
use support::{TestCell, TestResponse, agent, degraded, refused};

const PATH: &str = "/v1/calls/turn-credentials";

async fn cell_for(addr: SocketAddr) -> TestCell {
    TestCell::start_with_settings("cell.test", &turn_settings(addr)).await
}

async fn mint(cell: &TestCell, client: &TestClient) -> TestResponse {
    client.signed(cell, Method::POST, PATH, None).await
}

#[tokio::test]
async fn credentials_come_from_the_provider() {
    let stub = PushStub::start().await;
    let cell = cell_for(stub.addr).await;
    let client = TestClient::new_account(&cell).await;
    let response = mint(&cell, &client).await;
    assert_eq!(response.status, StatusCode::CREATED);
    let entry = &ice_servers()["iceServers"][1];
    let body = response.json();
    assert_eq!(body["urls"], entry["urls"]);
    assert_eq!(body["username"], entry["username"]);
    assert_eq!(body["credential"], entry["credential"]);
    assert_eq!(body["ttl"], 3600);
    let seen = stub.seen("/");
    assert_eq!(seen.len(), 1);
    let path = format!("/v1/turn/keys/{TURN_KEY_ID}/credentials/generate-ice-servers");
    assert_eq!(seen[0].path, path);
    assert_eq!(
        seen[0].headers[header::AUTHORIZATION],
        format!("Bearer {TURN_TOKEN}")
    );
    let sent: Value = serde_json::from_slice(&seen[0].body).unwrap();
    assert_eq!(sent, json!({"ttl": 3600}));
}

#[tokio::test]
async fn the_provider_is_told_nothing_about_the_device() {
    let stub = PushStub::start().await;
    let cell = cell_for(stub.addr).await;
    let client = TestClient::new_account(&cell).await;
    assert_eq!(mint(&cell, &client).await.status, StatusCode::CREATED);
    let identity = client.identity.verifying_key().to_bytes();
    let device_id = client.id().to_owned();
    let local = device_id.split('@').next().unwrap().to_owned();
    let names = [device_id, local, b64url(&identity), hex(&identity)];
    let seen = &stub.seen("/")[0];
    let mut sent = String::from_utf8_lossy(&seen.body).into_owned();
    sent.push_str(&seen.path);
    for (name, value) in &seen.headers {
        sent.push_str(name.as_str());
        sent.push_str(&String::from_utf8_lossy(value.as_bytes()));
    }
    for name in &names {
        assert!(!sent.contains(name.as_str()), "{name} reached the provider");
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

async fn unavailable_when_the_stub_answers(status: u16, body: &str) {
    let stub = PushStub::start().await;
    stub.answer("turn", status, body);
    let cell = cell_for(stub.addr).await;
    let client = TestClient::new_account(&cell).await;
    let response = mint(&cell, &client).await;
    refused(
        &response,
        StatusCode::SERVICE_UNAVAILABLE,
        "relay_provider_unavailable",
    );
}

#[tokio::test]
async fn provider_error_is_503() {
    unavailable_when_the_stub_answers(500, "").await;
}

#[tokio::test]
async fn answer_without_credentials_is_503() {
    let stun = json!({"iceServers": [{"urls": ["stun:stun.cloudflare.com:3478"]}]});
    unavailable_when_the_stub_answers(201, &stun.to_string()).await;
}

#[tokio::test]
async fn unreadable_answer_is_503() {
    unavailable_when_the_stub_answers(201, "not json").await;
}

#[tokio::test]
async fn a_url_that_is_not_stun_or_turn_is_503() {
    for url in [
        "https://relay.example/ice",
        "turnx:relay.example:3478",
        "http:turn",
    ] {
        let servers = json!({"iceServers": [{
            "urls": ["turn:turn.cloudflare.com:3478", url],
            "username": "user-1",
            "credential": "pass-1",
        }]});
        unavailable_when_the_stub_answers(201, &servers.to_string()).await;
    }
}

#[tokio::test]
async fn unreachable_provider_is_503() {
    let closed = Reserved::new().await;
    let cell = cell_for(closed.addr()).await;
    let client = TestClient::new_account(&cell).await;
    let response = mint(&cell, &client).await;
    refused(
        &response,
        StatusCode::SERVICE_UNAVAILABLE,
        "relay_provider_unavailable",
    );
}

#[tokio::test]
async fn not_configured_is_503() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let response = mint(&cell, &client).await;
    refused(
        &response,
        StatusCode::SERVICE_UNAVAILABLE,
        "calls_not_set_up",
    );
    assert_eq!(degraded(&cell).await, Value::Null);
}

#[tokio::test]
async fn unsigned_request_is_401() {
    let stub = PushStub::start().await;
    let cell = cell_for(stub.addr).await;
    let request = axum::http::Request::post(PATH).body(Body::empty()).unwrap();
    refused(
        &cell.send(request).await,
        StatusCode::UNAUTHORIZED,
        "signature",
    );
    assert!(stub.seen("/").is_empty());
}

#[tokio::test]
async fn an_agent_is_403() {
    let stub = PushStub::start().await;
    let cell = cell_for(stub.addr).await;
    let sponsor = TestClient::new_account(&cell).await;
    let paired = agent::pair_agent(&cell, &sponsor, 30).await;
    let response = mint(&cell, &paired.client).await;
    refused(&response, StatusCode::FORBIDDEN, "agents_may_not");
    assert!(stub.seen("/").is_empty());
}

async fn limited(stub: &PushStub) -> TestCell {
    TestCell::start_limited_with_settings("cell.test", &turn_settings(stub.addr)).await
}

#[tokio::test]
async fn mints_are_limited_per_account() {
    let stub = PushStub::start().await;
    let cell = limited(&stub).await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    for minted in 0..20 {
        let device = if minted % 2 == 0 { &first } else { &second };
        assert_eq!(mint(&cell, device).await.status, StatusCode::CREATED);
    }
    let over = mint(&cell, &second).await;
    refused(&over, StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    assert_eq!(over.headers[header::RETRY_AFTER], "60");
    let other = TestClient::new_account(&cell).await;
    assert_eq!(mint(&cell, &other).await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_failed_mint_spends_nothing() {
    let stub = PushStub::start().await;
    let cell = limited(&stub).await;
    let client = TestClient::new_account(&cell).await;
    stub.answer("turn", 500, "");
    for _ in 0..25 {
        let failed = mint(&cell, &client).await;
        assert_eq!(failed.status, StatusCode::SERVICE_UNAVAILABLE);
    }
    stub.heal("turn");
    assert_eq!(mint(&cell, &client).await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_failing_provider_is_degraded_until_a_mint_succeeds() {
    let stub = PushStub::start().await;
    let cell = cell_for(stub.addr).await;
    let client = TestClient::new_account(&cell).await;
    assert_eq!(degraded(&cell).await, Value::Null);
    stub.answer("turn", 500, "");
    let failed = mint(&cell, &client).await;
    assert_eq!(failed.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(degraded(&cell).await, json!(["turn"]));
    stub.heal("turn");
    assert_eq!(mint(&cell, &client).await.status, StatusCode::CREATED);
    assert_eq!(degraded(&cell).await, Value::Null);
}
