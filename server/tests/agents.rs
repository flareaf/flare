//! Agents once paired (docs/guidelines/agents.md A1 to A5): a token good
//! only for the groups a commit added the agent to, at its own rate and
//! inside the group's byte budget; renewal for the same key; revocation
//! that ends the token and the signature at once; and an own-account claim
//! that includes the account's agents.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};
use support::agent::{TestAgent, answer, approve, credential, decide, packages, pair_agent};
use support::client::{TestClient, b64url, random_bytes};
use support::group::{TestGroup, kinds, mailbox, welcome};
use support::stream::{closes, no_line_within, stream};
use support::{TestCell, TestResponse, key_package_ref};

#[path = "agents/renewal.rs"]
mod renewal;

/// A message sent with `token` as the bearer.
async fn send_with(
    cell: &TestCell,
    group_id: &str,
    token: &str,
    key: &str,
    bytes: &[u8],
) -> TestResponse {
    let request = Request::post(format!("/v1/groups/{group_id}/messages"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "message/mls")
        .header("idempotency-key", key);
    cell.send(request.body(Body::from(bytes.to_vec())).unwrap())
        .await
}

async fn sent(cell: &TestCell, group: &TestGroup, agent: &TestAgent) -> StatusCode {
    let key = b64url(&random_bytes(12));
    send_with(cell, &group.group_id, &agent.token, &key, b"hello")
        .await
        .status
}

/// Commits a welcome naming `bytes`, a key package of the agent's.
async fn welcome_package(cell: &TestCell, group: &mut TestGroup, bytes: &[u8]) -> StatusCode {
    let reference = key_package_ref(bytes, &cell.host);
    let welcomes = vec![welcome(&[reference], b"welcome")];
    group.commit(cell, welcomes, &[]).await.status
}

/// A sponsor, its agent and a group of the sponsor's the agent was
/// welcomed into.
async fn agent_in_a_group(cell: &TestCell, days: i64) -> (TestClient, TestAgent, TestGroup) {
    let sponsor = TestClient::new_account(cell).await;
    let agent = pair_agent(cell, &sponsor, days).await;
    let mut group = TestGroup::create(cell, &sponsor).await;
    let welcomed = welcome_package(cell, &mut group, &agent.key_packages[0]).await;
    assert_eq!(welcomed, StatusCode::OK);
    (sponsor, agent, group)
}

async fn renew(cell: &TestCell, by: &TestClient, agent_id: &str, body: Value) -> TestResponse {
    let path = format!("/v1/agents/{agent_id}/credential");
    by.signed(cell, Method::PUT, &path, Some(body)).await
}

async fn revoke(cell: &TestCell, by: &TestClient, agent_id: &str) -> StatusCode {
    let path = format!("/v1/agents/{agent_id}");
    by.signed(cell, Method::DELETE, &path, None).await.status
}

/// `token` with the character at `at` changed, keeping its shape.
fn changed(token: &str, at: usize) -> String {
    let mut bytes = token.as_bytes().to_vec();
    bytes[at] = if bytes[at] == b'a' { b'b' } else { b'a' };
    String::from_utf8(bytes).unwrap()
}

#[tokio::test]
async fn agent_send_into_its_group_is_202() {
    let cell = TestCell::start().await;
    let (sponsor, agent, group) = agent_in_a_group(&cell, 30).await;
    assert_eq!(sent(&cell, &group, &agent).await, StatusCode::ACCEPTED);
    assert!(kinds(&mailbox(&cell, &sponsor).await).contains(&"message"));
}

#[tokio::test]
async fn agent_send_into_another_group_is_403() {
    let cell = TestCell::start().await;
    let (sponsor, agent, _) = agent_in_a_group(&cell, 30).await;
    let other = TestGroup::create(&cell, &sponsor).await;
    assert_eq!(sent(&cell, &other, &agent).await, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn wrong_secret_or_unknown_selector_is_401() {
    let cell = TestCell::start().await;
    let (_, agent, group) = agent_in_a_group(&cell, 30).await;
    // The selector is characters 6 to 21, the secret 23 to the end.
    let wrong_secret = changed(&agent.token, 40);
    let unknown_selector = changed(&agent.token, 10);
    let mut bodies = Vec::new();
    for token in [wrong_secret, unknown_selector] {
        let refused = send_with(&cell, &group.group_id, &token, "key", b"hi").await;
        assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
        bodies.push(refused.json());
    }
    assert_eq!(bodies[0], bodies[1]);
    assert_eq!(bodies[0]["detail"], "agent token");
}

#[tokio::test]
async fn after_revoke_send_is_403_and_signature_is_401() {
    let cell = TestCell::start().await;
    let (sponsor, agent, group) = agent_in_a_group(&cell, 30).await;
    let mut body = stream(&cell, &agent.client, "?follow=true").await;
    // The welcome waits in its mailbox.
    let _ = support::stream::next_line(&mut body).await;
    no_line_within(&mut body, 100).await;
    let revoked = revoke(&cell, &sponsor, &agent.agent_id).await;
    assert_eq!(revoked, StatusCode::NO_CONTENT);
    closes(&mut body).await;
    assert_eq!(sent(&cell, &group, &agent).await, StatusCode::FORBIDDEN);
    let read = agent
        .client
        .signed(&cell, Method::GET, "/v1/mailbox?follow=false", None)
        .await;
    assert_eq!(read.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn after_expiry_send_is_403() {
    let cell = TestCell::start().await;
    let (_, agent, group) = agent_in_a_group(&cell, 1).await;
    cell.advance(86_400);
    assert_eq!(sent(&cell, &group, &agent).await, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn over_the_rate_is_429() {
    let cell = TestCell::start().await;
    let (_, agent, group) = agent_in_a_group(&cell, 30).await;
    for _ in 0..60 {
        assert_eq!(sent(&cell, &group, &agent).await, StatusCode::ACCEPTED);
    }
    let over = sent(&cell, &group, &agent).await;
    assert_eq!(over, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn an_agents_bytes_are_the_groups_bytes() {
    let cell = TestCell::start_limited().await;
    let (_, agent, group) = agent_in_a_group(&cell, 30).await;
    let largest = vec![7u8; cell.state.config.max_message_bytes];
    // Until the budget is down to what sends leave for a commit.
    let (bearer, mut count) = (group.bearer(), 0);
    loop {
        let key = format!("key-{count}");
        let response = send_with(&cell, &group.group_id, &bearer, &key, &largest).await;
        if response.status == StatusCode::TOO_MANY_REQUESTS {
            break;
        }
        assert_eq!(response.status, StatusCode::ACCEPTED);
        count += 1;
        assert!(count < 100);
    }
    let first = send_with(&cell, &group.group_id, &agent.token, "agent", &largest).await;
    assert_eq!(first.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn sponsor_can_welcome_its_agent() {
    let cell = TestCell::start().await;
    let (_, agent, _) = agent_in_a_group(&cell, 30).await;
    assert_eq!(kinds(&mailbox(&cell, &agent.client).await), ["welcome"]);
}

#[tokio::test]
async fn renewal_key_packages_can_be_welcomed() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let agent = pair_agent(&cell, &sponsor, 30).await;
    let fresh = packages();
    let key = agent.client.device_key();
    let renewed = renew(
        &cell,
        &sponsor,
        &agent.agent_id,
        credential(&sponsor, &key, 30, &cell, &fresh),
    )
    .await;
    assert_eq!(renewed.status, StatusCode::OK);
    let mut group = TestGroup::create(&cell, &sponsor).await;
    assert_eq!(
        welcome_package(&cell, &mut group, &fresh[1]).await,
        StatusCode::OK
    );
    assert_eq!(kinds(&mailbox(&cell, &agent.client).await), ["welcome"]);
}

/// What the sponsor's own claim hands out.
async fn own_claim(cell: &TestCell, sponsor: &TestClient) -> Vec<Vec<u8>> {
    let claimed = sponsor
        .signed(cell, Method::POST, "/v1/key-packages/claim", None)
        .await;
    claimed.key_packages().unwrap()
}

#[tokio::test]
async fn own_claim_includes_sponsored_agents() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let kept = pair_agent(&cell, &sponsor, 30).await;
    let published = kept.client.publish_key_packages(&cell, 2).await;
    let claimed = own_claim(&cell, &sponsor).await;
    assert_eq!(claimed, [published[0].clone()]);
    for given in &kept.key_packages {
        assert!(!claimed.contains(given));
    }

    let revoked = pair_agent(&cell, &sponsor, 30).await;
    revoked.client.publish_key_packages(&cell, 1).await;
    assert_eq!(
        revoke(&cell, &sponsor, &revoked.agent_id).await,
        StatusCode::NO_CONTENT
    );
    let ending = pair_agent(&cell, &sponsor, 1).await;
    ending.client.publish_key_packages(&cell, 1).await;
    cell.advance(86_400);
    assert_eq!(own_claim(&cell, &sponsor).await, [published[1].clone()]);
}

#[tokio::test]
async fn renew_moves_the_expiry() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let agent = pair_agent(&cell, &sponsor, 1).await;
    let key = agent.client.device_key();
    let renewed = renew(
        &cell,
        &sponsor,
        &agent.agent_id,
        credential(&sponsor, &key, 30, &cell, &[]),
    )
    .await;
    assert_eq!(renewed.status, StatusCode::OK);
    let expires_at = support::agent::rfc3339(cell.clock.unix() + 30 * 86_400);
    assert_eq!(renewed.json()["expires_at"], expires_at);
    cell.advance(86_400 + 1);
    let read = agent
        .client
        .signed(&cell, Method::GET, "/v1/mailbox?follow=false", None)
        .await;
    assert_eq!(read.status, StatusCode::OK);
}

#[tokio::test]
async fn renew_with_another_subject_key_is_422() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let agent = pair_agent(&cell, &sponsor, 30).await;
    let other = TestClient::generate().device_key();
    let renewed = renew(
        &cell,
        &sponsor,
        &agent.agent_id,
        credential(&sponsor, &other, 30, &cell, &[]),
    )
    .await;
    assert_eq!(renewed.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn renew_of_a_revoked_or_foreign_agent_is_404() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let other = TestClient::new_account(&cell).await;
    let agent = pair_agent(&cell, &sponsor, 30).await;
    let key = agent.client.device_key();
    let foreign = renew(
        &cell,
        &other,
        &agent.agent_id,
        credential(&other, &key, 30, &cell, &[]),
    )
    .await;
    assert_eq!(foreign.status, StatusCode::NOT_FOUND);
    assert_eq!(
        revoke(&cell, &sponsor, &agent.agent_id).await,
        StatusCode::NO_CONTENT
    );
    let revoked = renew(
        &cell,
        &sponsor,
        &agent.agent_id,
        credential(&sponsor, &key, 30, &cell, &[]),
    )
    .await;
    assert_eq!(revoked.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn revoke_twice_is_204() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let agent = pair_agent(&cell, &sponsor, 30).await;
    for _ in 0..2 {
        assert_eq!(
            revoke(&cell, &sponsor, &agent.agent_id).await,
            StatusCode::NO_CONTENT
        );
    }
    let listed = sponsor
        .signed(&cell, Method::GET, "/v1/agents", None)
        .await
        .json();
    assert!(listed[0]["revoked_at"].is_string());
}

#[tokio::test]
async fn revoke_of_a_foreign_agent_is_404() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let other = TestClient::new_account(&cell).await;
    let agent = pair_agent(&cell, &sponsor, 30).await;
    assert_eq!(
        revoke(&cell, &other, &agent.agent_id).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        revoke(&cell, &sponsor, "not-an-agent").await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn list_shows_only_my_agents() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let other = TestClient::new_account(&cell).await;
    let mine = pair_agent(&cell, &sponsor, 30).await;
    let theirs = pair_agent(&cell, &other, 30).await;
    let ids = |listed: Value| -> Vec<Value> {
        listed
            .as_array()
            .unwrap()
            .iter()
            .map(|agent| agent["agent_id"].clone())
            .collect()
    };
    let listed = sponsor
        .signed(&cell, Method::GET, "/v1/agents", None)
        .await
        .json();
    assert_eq!(ids(listed), [json!(mine.agent_id)]);
    let listed = other
        .signed(&cell, Method::GET, "/v1/agents", None)
        .await
        .json();
    assert_eq!(ids(listed), [json!(theirs.agent_id)]);
}

#[tokio::test]
async fn an_agent_cannot_answer_decide_renew_or_revoke() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let agent = pair_agent(&cell, &sponsor, 30).await;
    let me = &agent.client;
    let (id, _) = support::agent::TestHost::new().open(&cell).await;
    assert_eq!(answer(&cell, me, &id).await, StatusCode::FORBIDDEN);
    let key = me.device_key();
    let body = approve(credential(&sponsor, &key, 30, &cell, &[]));
    assert_eq!(
        decide(&cell, me, &id, body).await.status,
        StatusCode::FORBIDDEN
    );
    let renewed = renew(
        &cell,
        me,
        &agent.agent_id,
        credential(&sponsor, &key, 30, &cell, &[]),
    )
    .await;
    assert_eq!(renewed.status, StatusCode::FORBIDDEN);
    assert_eq!(
        revoke(&cell, me, &agent.agent_id).await,
        StatusCode::FORBIDDEN
    );
    let listed = me.signed(&cell, Method::GET, "/v1/agents", None).await;
    assert_eq!(listed.status, StatusCode::FORBIDDEN);
}
