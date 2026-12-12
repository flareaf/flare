//! The agents switch (docs/guidelines/release.md R7; docs/guidelines/agents.md
//! A7): with `FLARE_AGENTS` off a cell refuses every pairing operation, a
//! renewal, and an agent's token and signature, with 503
//! `agents_not_offered`; a person still lists and revokes their agents.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};
use support::agent::{
    PAIRINGS, TestHost, approve, credential, decide, find, open_with, pair_agent, wait,
};
use support::client::{TestClient, b64url, random_bytes};
use support::group::{TestGroup, welcome};
use support::{TestCell, TestResponse, key_package_ref};

const OFF: &str = "agents_not_offered";

fn off() -> Vec<(&'static str, String)> {
    vec![("FLARE_AGENTS", "off".to_owned())]
}

fn refused(response: &TestResponse) -> bool {
    response.status == StatusCode::SERVICE_UNAVAILABLE && response.json()["code"] == OFF
}

async fn send_as_agent(cell: &TestCell, group_id: &str, token: &str) -> TestResponse {
    let request = Request::post(format!("/v1/groups/{group_id}/messages"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "message/mls")
        .header("idempotency-key", b64url(&random_bytes(12)));
    cell.send(request.body(Body::from(&b"hello"[..])).unwrap())
        .await
}

async fn renew(cell: &TestCell, by: &TestClient, agent_id: &str, body: Value) -> TestResponse {
    let path = format!("/v1/agents/{agent_id}/credential");
    by.signed(cell, Method::PUT, &path, Some(body)).await
}

#[tokio::test]
async fn every_pairing_operation_is_refused_when_off() {
    let cell = TestCell::start_with_settings("cell.test", &off()).await;
    let sponsor = TestClient::new_account(&cell).await;
    let host = TestHost::new();
    let body = host.open_body();
    let opened = open_with(&cell, &body, None).await;
    assert!(refused(&opened), "{}", opened.status);
    assert!(refused(&find(&cell, &sponsor, "4821").await));
    let id = b64url(&random_bytes(16));
    let path = format!("{PAIRINGS}/{id}/answer");
    let answered = sponsor
        .signed(&cell, Method::PUT, &path, Some(json!({"answer": "AA"})))
        .await;
    assert!(refused(&answered));
    assert!(refused(&host.details(&cell, &id, b"details").await));
    let key = host.agent.device_key();
    let decision = approve(credential(&sponsor, &key, 30, &cell, &[]));
    assert!(refused(&decide(&cell, &sponsor, &id, decision).await));
    assert!(refused(&wait(&cell, &id, None, None, None).await));
    let request = Request::put(format!("/v1/cells/pairings/{id}/decision"))
        .header(header::CONTENT_TYPE, "application/json");
    let between_cells = cell.send(request.body(Body::from("{}")).unwrap()).await;
    assert!(refused(&between_cells));
}

#[tokio::test]
async fn an_agent_paired_while_on_is_stopped_when_off_and_can_be_removed() {
    let mut cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    // On: all four legs of a pairing, a renewal, a send with the token.
    let agent = pair_agent(&cell, &sponsor, 7).await;
    let mut group = TestGroup::create(&cell, &sponsor).await;
    let reference = key_package_ref(&agent.key_packages[0], &cell.host);
    let welcomes = vec![welcome(&[reference], b"welcome")];
    assert_eq!(
        group.commit(&cell, welcomes, &[]).await.status,
        StatusCode::OK
    );
    let key = agent.client.device_key();
    let longer = credential(&sponsor, &key, 30, &cell, &[]);
    let renewed = renew(&cell, &sponsor, &agent.agent_id, longer).await;
    assert_eq!(renewed.status, StatusCode::OK);
    let sent = send_as_agent(&cell, &group.group_id, &agent.token).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    let signed = agent.client.signed(&cell, Method::GET, "/v1/agents", None);
    assert_eq!(signed.await.json()["code"], "agents_may_not");

    cell.reconfigure(&off());
    let described = cell
        .send(Request::get("/v1/cell").body(Body::empty()).unwrap())
        .await;
    assert_eq!(described.json()["agents"], false);
    let again = credential(&sponsor, &key, 30, &cell, &[]);
    assert!(refused(
        &renew(&cell, &sponsor, &agent.agent_id, again).await
    ));
    assert!(refused(
        &send_as_agent(&cell, &group.group_id, &agent.token).await
    ));
    let signed = agent.client.signed(&cell, Method::GET, "/v1/agents", None);
    assert!(refused(&signed.await));

    // The person still sees the agent and removes it.
    let listed = sponsor.signed(&cell, Method::GET, "/v1/agents", None).await;
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(listed.json()[0]["agent_id"], agent.agent_id.as_str());
    let path = format!("/v1/agents/{}", agent.agent_id);
    let revoked = sponsor.signed(&cell, Method::DELETE, &path, None).await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT);

    // Turned on again, the removed agent stays removed.
    cell.reconfigure(&[]);
    let sent = send_as_agent(&cell, &group.group_id, &agent.token).await;
    assert_eq!(sent.status, StatusCode::FORBIDDEN);
    let listed = sponsor.signed(&cell, Method::GET, "/v1/agents", None).await;
    assert!(listed.json()[0]["revoked_at"].is_string());
}
