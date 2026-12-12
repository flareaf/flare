//! A key is registered only by whoever holds it (docs/guidelines/agents.md
//! A1 to A5): the host's details are signed by the key they name, an
//! approval counts only for that key, and the network that sends details
//! is limited before any signature is verified.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use serde_json::json;
use support::TestCell;
use support::agent::{
    CLAIM, PAIRINGS, TestHost, answer, approve, credential, decide, detailed, find, open_with, wait,
};
use support::client::{Signing, TestClient, b64url, random_bytes};

async fn state(cell: &TestCell, id: &str) -> serde_json::Value {
    wait(cell, id, None, None, None).await.json()["state"].clone()
}

async fn no_agents(cell: &TestCell, sponsor: &TestClient) {
    let listed = sponsor.signed(cell, Method::GET, "/v1/agents", None).await;
    assert_eq!(listed.json(), json!([]));
}

/// A pairing `sponsor` has answered, and its host.
async fn answered(cell: &TestCell, sponsor: &TestClient) -> (TestHost, String) {
    let host = TestHost::new();
    let (id, code) = host.open(cell).await;
    assert_eq!(find(cell, sponsor, &code).await.status, StatusCode::OK);
    assert_eq!(answer(cell, sponsor, &id).await, StatusCode::NO_CONTENT);
    (host, id)
}

#[tokio::test]
async fn details_not_signed_by_the_key_in_the_body_are_401() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (host, id) = answered(&cell, &sponsor).await;
    let named = host.agent.device_key();
    let other = TestClient::generate();
    for keyid in [other.key_id(), host.agent.key_id()] {
        let left = host
            .details_as(&cell, &id, b"sealed", &named, &other, &keyid)
            .await;
        assert_eq!(left.status, StatusCode::UNAUTHORIZED, "{keyid}");
    }
    let body = json!({"details": b64url(b"sealed"), "agent_key": b64url(&named)});
    let unsigned = Request::put(format!("{PAIRINGS}/{id}/details"))
        .header(header::HOST, &cell.host)
        .header(header::CONTENT_TYPE, "application/json")
        .header(CLAIM, &host.claim)
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    assert_eq!(cell.send(unsigned).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(state(&cell, &id).await, "answered");

    let keyid = host.agent.key_id();
    let short = random_bytes(31);
    let left = host
        .details_as(&cell, &id, b"sealed", &short, &host.agent, &keyid)
        .await;
    assert_eq!(left.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn approval_for_another_key_is_422_and_makes_no_agent() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (host, id) = detailed(&cell, &sponsor).await;
    let other = TestClient::generate().device_key();
    let wrong = approve(credential(&sponsor, &other, 30, &cell, &[]));
    let decided = decide(&cell, &sponsor, &id, wrong).await;
    assert_eq!(decided.status, StatusCode::UNPROCESSABLE_ENTITY);
    no_agents(&cell, &sponsor).await;
    assert_eq!(state(&cell, &id).await, "detailed");
    let proved = host.agent.device_key();
    let right = approve(credential(&sponsor, &proved, 30, &cell, &[]));
    assert_eq!(
        decide(&cell, &sponsor, &id, right).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_key_that_was_only_learned_cannot_be_made_an_agent() {
    let cell = TestCell::start().await;
    let victim = TestClient::generate();
    let learned = victim.device_key();
    let mallory = TestClient::new_account(&cell).await;

    // Details naming the learned key, signed with mallory's own.
    let (host, id) = answered(&cell, &mallory).await;
    let keyid = host.agent.key_id();
    let left = host
        .details_as(&cell, &id, b"sealed", &learned, &host.agent, &keyid)
        .await;
    assert_eq!(left.status, StatusCode::UNAUTHORIZED);

    // Details proved with mallory's own key, then a credential for the
    // learned one.
    let (_, id) = detailed(&cell, &mallory).await;
    let decided = decide(
        &cell,
        &mallory,
        &id,
        approve(credential(&mallory, &learned, 30, &cell, &[])),
    )
    .await;
    assert_eq!(decided.status, StatusCode::UNPROCESSABLE_ENTITY);
    no_agents(&cell, &mallory).await;

    let made = victim
        .register(&cell, "/v1/accounts", &victim.account_body())
        .await;
    assert_eq!(made.status, StatusCode::CREATED);
}

/// Details from the network `forwarded` names, naming the host's key and
/// signed by another.
async fn forged_details(
    cell: &TestCell,
    host: &TestHost,
    id: &str,
    forwarded: &str,
) -> support::TestResponse {
    let signer = TestClient::generate();
    let nonce = signer.nonce(cell).await;
    let keyid = signer.key_id();
    let with = Signing {
        keyid: &keyid,
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let body = json!({"details": b64url(b"sealed"), "agent_key": host.agent.key_id()});
    let body = serde_json::to_vec(&body).unwrap();
    let path = format!("{PAIRINGS}/{id}/details");
    let mut request = signer.request(cell, Method::PUT, &path, Some(&body), &with);
    let headers = request.headers_mut();
    headers.insert(CLAIM, host.claim.parse().unwrap());
    headers.insert("x-forwarded-for", forwarded.parse().unwrap());
    cell.send(request).await
}

#[tokio::test]
async fn details_are_limited_per_network_before_the_signature() {
    let cell = TestCell::start_limited().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (host, id) = answered(&cell, &sponsor).await;
    let here = "203.0.113.9";
    for _ in 0..20 {
        let left = forged_details(&cell, &host, &id, here).await;
        assert_eq!(left.status, StatusCode::UNAUTHORIZED);
    }
    let over = forged_details(&cell, &host, &id, here).await;
    assert_eq!(over.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        over.headers[header::CONTENT_TYPE],
        "application/problem+json"
    );
    let elsewhere = forged_details(&cell, &host, &id, "198.51.100.9").await;
    assert_eq!(elsewhere.status, StatusCode::UNAUTHORIZED);
    let opened = open_with(&cell, &host.open_body(), Some(here)).await;
    assert_eq!(opened.status, StatusCode::CREATED);
}
