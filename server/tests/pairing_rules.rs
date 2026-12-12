//! What a pairing refuses (docs/guidelines/agents.md A1 to A5): a leg out of
//! order, a caller other than the one the pairing names, sizes past their
//! caps, a credential that is not an agent's signed by the sponsor within
//! 30 days, and too many opens or empty finds.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::collections::HashSet;

use axum::http::{Method, StatusCode, header};
use serde_json::{Value, json};
use support::agent::{
    PAIRINGS, TestHost, answer, answer_bytes, approve, credential, credential_with, decide,
    detailed, find, open_with, packages, rfc3339, wait,
};
use support::client::{Signing, TestClient, b64url, random_bytes};
use support::{TestCell, TestResponse};

const PROBLEM_JSON: &str = "application/problem+json";

fn problem(response: &TestResponse, status: StatusCode) {
    assert_eq!(response.status, status);
    assert_eq!(response.headers[header::CONTENT_TYPE], PROBLEM_JSON);
}

/// A decision on a pairing `host` detailed, approving with `credential`.
async fn approve_with(
    cell: &TestCell,
    by: &TestClient,
    id: &str,
    credential: Value,
) -> TestResponse {
    decide(cell, by, id, approve(credential)).await
}

async fn state(cell: &TestCell, id: &str) -> Value {
    wait(cell, id, None, None, None).await.json()["state"].clone()
}

async fn agents(cell: &TestCell, sponsor: &TestClient) -> Value {
    sponsor
        .signed(cell, Method::GET, "/v1/agents", None)
        .await
        .json()
}

/// The host's details sent with `claim` as the header, or none.
async fn details_with_claim(
    cell: &TestCell,
    host: &TestHost,
    id: &str,
    claim: Option<&str>,
) -> StatusCode {
    let agent = &host.agent;
    let nonce = agent.nonce(cell).await;
    let keyid = agent.key_id();
    let with = Signing {
        keyid: &keyid,
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let body = json!({"details": b64url(b"sealed"), "agent_key": keyid});
    let body = serde_json::to_vec(&body).unwrap();
    let path = format!("{PAIRINGS}/{id}/details");
    let mut request = agent.request(cell, Method::PUT, &path, Some(&body), &with);
    if let Some(claim) = claim {
        request
            .headers_mut()
            .insert("flare-pairing-claim", claim.parse().unwrap());
    }
    cell.send(request).await.status
}

#[tokio::test]
async fn second_answer_is_409() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (id, _) = TestHost::new().open(&cell).await;
    assert_eq!(answer(&cell, &sponsor, &id).await, StatusCode::NO_CONTENT);
    assert_eq!(answer(&cell, &sponsor, &id).await, StatusCode::CONFLICT);
    let other = TestClient::new_account(&cell).await;
    assert_eq!(answer(&cell, &other, &id).await, StatusCode::CONFLICT);
}

#[tokio::test]
async fn answer_by_an_agent_is_403() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let agent = sponsor
        .store_agent(&cell, Some(cell.clock.unix() + 86_400))
        .await;
    let (id, code) = TestHost::new().open(&cell).await;
    assert_eq!(answer(&cell, &agent, &id).await, StatusCode::FORBIDDEN);
    assert_eq!(
        find(&cell, &agent, &code).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(state(&cell, &id).await, "waiting");
}

#[tokio::test]
async fn details_before_answer_is_409() {
    let cell = TestCell::start().await;
    let host = TestHost::new();
    let (id, _) = host.open(&cell).await;
    assert_eq!(
        host.details(&cell, &id, b"sealed").await.status,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn details_twice_is_409() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (host, id) = detailed(&cell, &sponsor).await;
    assert_eq!(
        host.details(&cell, &id, b"again").await.status,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn details_with_a_wrong_or_missing_claim_is_403() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let host = TestHost::new();
    let (id, _) = host.open(&cell).await;
    assert_eq!(answer(&cell, &sponsor, &id).await, StatusCode::NO_CONTENT);
    let wrong = b64url(&random_bytes(32));
    for claim in [Some(wrong.as_str()), Some("not base64!"), None] {
        let status = details_with_claim(&cell, &host, &id, claim).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{claim:?}");
    }
    assert_eq!(state(&cell, &id).await, "answered");
}

#[tokio::test]
async fn decide_before_details_is_409() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let host = TestHost::new();
    let (id, _) = host.open(&cell).await;
    assert_eq!(answer(&cell, &sponsor, &id).await, StatusCode::NO_CONTENT);
    let key = host.agent.device_key();
    let decided = approve_with(
        &cell,
        &sponsor,
        &id,
        credential(&sponsor, &key, 30, &cell, &[]),
    )
    .await;
    assert_eq!(decided.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn decide_by_another_account_is_409() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let other = TestClient::new_account(&cell).await;
    let (host, id) = detailed(&cell, &sponsor).await;
    let key = host.agent.device_key();
    let decided = approve_with(&cell, &other, &id, credential(&other, &key, 30, &cell, &[])).await;
    assert_eq!(decided.status, StatusCode::CONFLICT);
    let refused = decide(&cell, &other, &id, json!({"approve": false})).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert_eq!(state(&cell, &id).await, "detailed");
}

#[tokio::test]
async fn only_the_device_that_answered_decides() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let second = sponsor.add_device(&cell).await;
    let (host, id) = detailed(&cell, &sponsor).await;
    let key = host.agent.device_key();
    let decided = approve_with(
        &cell,
        &second,
        &id,
        credential(&sponsor, &key, 30, &cell, &[]),
    )
    .await;
    assert_eq!(decided.status, StatusCode::CONFLICT);
    let refused = decide(&cell, &second, &id, json!({"approve": false})).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert_eq!(state(&cell, &id).await, "detailed");
    assert_eq!(agents(&cell, &sponsor).await, json!([]));
    let decided = approve_with(
        &cell,
        &sponsor,
        &id,
        credential(&sponsor, &key, 30, &cell, &[]),
    )
    .await;
    assert_eq!(decided.status, StatusCode::OK);
}

#[tokio::test]
async fn bad_hello_or_claim_hash_is_422() {
    let cell = TestCell::start().await;
    let hash = b64url(&random_bytes(32));
    let long = json!({"hello": b64url(&random_bytes(4097)), "claim_hash": hash});
    problem(
        &open_with(&cell, &long, None).await,
        StatusCode::UNPROCESSABLE_ENTITY,
    );
    let short = json!({"hello": b64url(b"hi"), "claim_hash": b64url(&random_bytes(31))});
    problem(
        &open_with(&cell, &short, None).await,
        StatusCode::UNPROCESSABLE_ENTITY,
    );
    let at_cap = json!({"hello": b64url(&random_bytes(4096)), "claim_hash": hash});
    assert_eq!(
        open_with(&cell, &at_cap, None).await.status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn oversized_answer_or_details_is_422() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let host = TestHost::new();
    let (id, _) = host.open(&cell).await;
    let over = answer_bytes(&cell, &sponsor, &id, 4097).await;
    assert_eq!(over, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        answer_bytes(&cell, &sponsor, &id, 4096).await,
        StatusCode::NO_CONTENT
    );
    let over = host.details(&cell, &id, &random_bytes(16_385)).await;
    assert_eq!(over.status, StatusCode::UNPROCESSABLE_ENTITY);
    let at_cap = host.details(&cell, &id, &random_bytes(16_384)).await;
    assert_eq!(at_cap.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn approve_without_reply_or_credential_is_422() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (host, id) = detailed(&cell, &sponsor).await;
    let key = host.agent.device_key();
    let made = credential(&sponsor, &key, 30, &cell, &[]);
    let no_reply = json!({"approve": true, "credential": made});
    let no_credential = json!({"approve": true, "reply": b64url(b"reply")});
    for body in [no_reply, no_credential] {
        let decided = decide(&cell, &sponsor, &id, body).await;
        problem(&decided, StatusCode::UNPROCESSABLE_ENTITY);
    }
    assert_eq!(state(&cell, &id).await, "detailed");
}

#[tokio::test]
async fn opening_pairings_is_limited_per_network() {
    let cell = TestCell::start_limited().await;
    let host = TestHost::new();
    let here = Some("203.0.113.7");
    let mut codes = HashSet::new();
    for _ in 0..20 {
        let opened = open_with(&cell, &host.open_body(), here).await;
        assert_eq!(opened.status, StatusCode::CREATED);
        codes.insert(opened.json()["code_selector"].as_str().unwrap().to_owned());
    }
    assert_eq!(codes.len(), 20);
    for _ in 0..1100 {
        let refused = open_with(&cell, &host.open_body(), here).await;
        problem(&refused, StatusCode::TOO_MANY_REQUESTS);
        assert!(refused.json().get("pairing_id").is_none());
    }
    let elsewhere = open_with(&cell, &host.open_body(), Some("198.51.100.7")).await;
    assert_eq!(elsewhere.status, StatusCode::CREATED);
    assert!(elsewhere.json()["code_selector"].is_string());
}

#[tokio::test]
async fn finding_codes_is_limited_per_account_and_network() {
    let cell = TestCell::start_limited().await;
    let walker = TestClient::new_account(&cell).await;
    let other = TestClient::new_account(&cell).await;
    let (_, code) = TestHost::new().open(&cell).await;
    let mut misses = (0..1000)
        .map(|n| format!("0{n:03}"))
        .filter(|tried| *tried != code);
    for _ in 0..10 {
        let tried = misses.next().unwrap();
        assert_eq!(
            find(&cell, &walker, &tried).await.status,
            StatusCode::NOT_FOUND
        );
    }
    // Out of finds, the right code is refused like a wrong one: a refusal
    // says nothing about the code.
    problem(
        &find(&cell, &walker, &code).await,
        StatusCode::TOO_MANY_REQUESTS,
    );
    // Another account on the same network shares the network's budget.
    problem(
        &find(&cell, &other, &code).await,
        StatusCode::TOO_MANY_REQUESTS,
    );
    // One find comes back a minute later.
    cell.advance(60);
    assert_eq!(find(&cell, &other, &code).await.status, StatusCode::OK);
}

#[tokio::test]
async fn credential_31_days_ahead_is_422() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (host, id) = detailed(&cell, &sponsor).await;
    let key = host.agent.device_key();
    let decided = approve_with(
        &cell,
        &sponsor,
        &id,
        credential(&sponsor, &key, 31, &cell, &packages()),
    )
    .await;
    problem(&decided, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn credential_signed_by_another_identity_is_422() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let stranger = TestClient::generate();
    let (host, id) = detailed(&cell, &sponsor).await;
    let key = host.agent.device_key();
    let decided = approve_with(
        &cell,
        &sponsor,
        &id,
        credential(&stranger, &key, 30, &cell, &[]),
    )
    .await;
    problem(&decided, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn device_kind_credential_is_422() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (host, id) = detailed(&cell, &sponsor).await;
    let not_after = cell.clock.unix() + 86_400;
    let key = host.agent.device_key();
    let made = credential_with(1, &sponsor, &key, not_after, &rfc3339(not_after), &[]);
    problem(
        &approve_with(&cell, &sponsor, &id, made).await,
        StatusCode::UNPROCESSABLE_ENTITY,
    );
}

#[tokio::test]
async fn expires_at_that_differs_from_the_envelope_is_422() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (host, id) = detailed(&cell, &sponsor).await;
    let not_after = cell.clock.unix() + 86_400;
    let key = host.agent.device_key();
    let made = credential_with(2, &sponsor, &key, not_after, &rfc3339(not_after - 1), &[]);
    problem(
        &approve_with(&cell, &sponsor, &id, made).await,
        StatusCode::UNPROCESSABLE_ENTITY,
    );
    let stated = credential_with(2, &sponsor, &key, not_after, &rfc3339(not_after), &[]);
    assert_eq!(
        approve_with(&cell, &sponsor, &id, stated).await.status,
        StatusCode::OK
    );
}
