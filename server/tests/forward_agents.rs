//! Pairings and agents across cells (docs/guidelines/agents.md A2, A5, A6; cells.md C7, C8).
//!
//! `cells[0]` is `c1.test` (number 0) and `cells[1]` is `c2.test` (number
//! 1). The sponsor is homed on `cells[0]`; the host opens its pairing on
//! `cells[1]`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::address::{DeviceId, PairingId};
use flare_server::store::accounts::{DeviceKind, NewDeviceRow};
use flare_server::store::agents::NewAgent;
use serde_json::{Value, json};
use support::agent::{
    CLAIM, PAIRINGS, TestHost, answer, approve, credential, decide, find, packages, wait,
};
use support::client::{Signing, TestClient, b64url, build_credential, random_bytes};
use support::group::{TestGroup, kinds, mailbox, welcome};
use support::server::TestServer;
use support::stream::{closes, next_line, open, stream};
use support::{TestCell, TestResponse, key_package_ref};

async fn pair() -> (TestServer, TestClient) {
    let server = TestServer::start_pair().await;
    let sponsor = TestClient::new_account(&server.cells[0]).await;
    (server, sponsor)
}

/// The stored state of the pairing on `cell`, as the API names it.
async fn state_on(cell: &TestCell, id: &str) -> Option<String> {
    let id: PairingId = id.parse().unwrap();
    let row = cell.state.store.pairing_get(id).await.unwrap()?;
    let state = serde_json::to_value(row.state).unwrap();
    Some(state.as_str().unwrap().to_owned())
}

/// The sponsor approves the host's key on its own cell; the decision.
async fn approved(server: &TestServer, sponsor: &TestClient, host: &TestHost, id: &str) -> Value {
    let key = host.agent.device_key();
    let body = approve(credential(sponsor, &key, 7, &server.cells[0], &packages()));
    let decided = decide(&server.cells[0], sponsor, id, body).await;
    assert_eq!(decided.status, StatusCode::OK, "{:?}", decided.body);
    decided.json()
}

fn send(group_id: &str, bearer: &str) -> Request<Body> {
    let request = Request::post(format!("/v1/groups/{group_id}/messages"))
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .header(header::CONTENT_TYPE, "message/mls")
        .header("idempotency-key", b64url(&random_bytes(12)));
    request.body(Body::from(b"hello".to_vec())).unwrap()
}

#[tokio::test]
async fn pairing_legs_route_by_the_pairing_ids_host() {
    let (server, sponsor) = pair().await;
    let host = TestHost::new();
    let (id, code) = host.open(&server.cells[1]).await;
    assert_eq!(
        find(&server.cells[0], &sponsor, &code).await.status,
        StatusCode::OK
    );
    assert_eq!(
        answer(&server.cells[0], &sponsor, &id).await,
        StatusCode::NO_CONTENT
    );
    let pairing_id: PairingId = id.parse().unwrap();
    let row = server.cells[1].state.store.pairing_get(pairing_id).await;
    assert_eq!(
        row.unwrap().unwrap().answered_by.as_deref(),
        Some(sponsor.id())
    );
    let left = host.details(&server.cells[1], &id, &random_bytes(64)).await;
    assert_eq!(left.status, StatusCode::NO_CONTENT);
    let read = wait(&server.cells[0], &id, None, Some(&host.claim), None).await;
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(read.json()["state"], "detailed");
    let wrong = b64url(&random_bytes(32));
    let refused = wait(&server.cells[0], &id, None, Some(&wrong), None).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    server.stop().await;
}

#[tokio::test]
async fn pairing_details_is_not_forwarded() {
    let (server, sponsor) = pair().await;
    let host = TestHost::new();
    let (id, code) = host.open(&server.cells[1]).await;
    assert_eq!(
        find(&server.cells[0], &sponsor, &code).await.status,
        StatusCode::OK
    );
    assert_eq!(
        answer(&server.cells[0], &sponsor, &id).await,
        StatusCode::NO_CONTENT
    );
    let local = host.details(&server.cells[0], &id, &random_bytes(64)).await;
    assert_eq!(local.status, StatusCode::NOT_FOUND);
    assert_eq!(local.json()["detail"], "no such pairing");
    // Signed for the pairing's cell and sent to the other: refused there.
    let nonce = host.agent.nonce(&server.cells[0]).await;
    let keyid = host.agent.key_id();
    let with = Signing {
        keyid: &keyid,
        nonce: &nonce,
        created: server.cells[0].clock.unix(),
    };
    let key = host.agent.device_key();
    let body = json!({"details": b64url(&random_bytes(64)), "agent_key": b64url(&key)});
    let body = serde_json::to_vec(&body).unwrap();
    let path = format!("{PAIRINGS}/{id}/details");
    let mut request = host
        .agent
        .request(&server.cells[1], Method::PUT, &path, Some(&body), &with);
    request
        .headers_mut()
        .insert(CLAIM, host.claim.parse().unwrap());
    assert_eq!(
        server.cells[0].send(request).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        state_on(&server.cells[1], &id).await,
        Some("answered".to_owned())
    );
    server.stop().await;
}

#[tokio::test]
async fn pairing_find_is_forwarded_by_first_digit() {
    let (server, sponsor) = pair().await;
    let host = TestHost::new();
    let (id, code) = host.open(&server.cells[1]).await;
    assert!(code.starts_with('1'));
    let found = find(&server.cells[0], &sponsor, &code).await;
    assert_eq!(found.status, StatusCode::OK);
    assert_eq!(found.json()["pairing_id"], id.as_str());
    let nowhere = find(&server.cells[0], &sponsor, "7123").await;
    assert_eq!(nowhere.status, StatusCode::NOT_FOUND);
    server.stop().await;
}

#[tokio::test]
async fn a_pairing_on_another_cell_makes_an_agent_on_its_sponsors() {
    let (server, sponsor) = pair().await;
    let (host, id) = server.detailed_across(1, &sponsor).await;
    let decided = approved(&server, &sponsor, &host, &id).await;
    let read = host.wait(&server.cells[1], &id).await.json();
    assert_eq!(read["state"], "approved");
    assert_eq!(read["agent_id"], decided["agent_id"]);
    let agent_id = read["agent_id"].as_str().unwrap().to_owned();
    assert!(agent_id.ends_with("@c1.test"));
    assert!(read["reply"].is_string());
    assert!(read["delivery_token"].is_string());
    let again = host.wait(&server.cells[1], &id).await.json();
    assert!(again["delivery_token"].is_null());
    let agent: DeviceId = agent_id.parse().unwrap();
    let identity = sponsor.identity.verifying_key().to_bytes();
    let (home, there) = (&server.cells[0].state.store, &server.cells[1].state.store);
    assert!(home.device_get(agent.clone()).await.unwrap().is_some());
    assert_eq!(home.agents_of(identity).await.unwrap().len(), 1);
    assert!(there.device_get(agent).await.unwrap().is_none());
    assert!(there.agents_of(identity).await.unwrap().is_empty());
    assert!(there.device_list(identity).await.unwrap().is_empty());
    assert!(!there.account_exists(identity).await.unwrap());
    server.stop().await;
}

#[tokio::test]
async fn the_agent_lives_on_its_sponsors_cell() {
    let (server, sponsor) = pair().await;
    let agent = server.pair_agent_across(1, &sponsor, 7).await;
    let home = &server.cells[0];
    let read = open(home, &agent.client, "?follow=false").await;
    assert_eq!(read.status(), StatusCode::OK);
    let elsewhere = open(&server.cells[1], &agent.client, "?follow=false").await;
    assert_eq!(elsewhere.status(), StatusCode::UNAUTHORIZED);
    let mut group = TestGroup::create(home, &sponsor).await;
    let reference = key_package_ref(&agent.key_packages[0], &home.host);
    let welcomed = group
        .commit(home, vec![welcome(&[reference], b"w")], &[])
        .await;
    assert_eq!(welcomed.status, StatusCode::OK);
    let mut body = stream(home, &agent.client, "?follow=true").await;
    assert_eq!(next_line(&mut body).await["kind"], "welcome");
    let sent = home.send(send(&group.group_id, &agent.token)).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    // The cell cannot tell who sent: the agent's own mailbox has it too.
    assert_eq!(next_line(&mut body).await["kind"], "message");
    let listed = sponsor.signed(home, Method::GET, "/v1/agents", None).await;
    assert_eq!(listed.json()[0]["agent_id"], agent.agent_id.as_str());
    // A sponsor whose cross-cell decision answer was lost finds it by key.
    let key = b64url(&agent.client.device_key());
    assert_eq!(listed.json()[0]["agent_key"], key);
    let published = agent.client.publish_key_packages(home, 1).await;
    let claim = "/v1/key-packages/claim";
    let claimed = sponsor.signed(home, Method::POST, claim, None).await;
    assert_eq!(claimed.key_packages(), Ok(published));
    let path = format!("/v1/agents/{}", agent.agent_id);
    let revoked = sponsor.signed(home, Method::DELETE, &path, None).await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT);
    closes(&mut body).await;
    let after = home.send(send(&group.group_id, &agent.token)).await;
    assert_eq!(after.status, StatusCode::FORBIDDEN);
    let agent_id: DeviceId = agent.agent_id.parse().unwrap();
    let there = server.cells[1].state.store.device_get(agent_id).await;
    assert!(there.unwrap().is_none());
    server.stop().await;
}

#[tokio::test]
async fn a_credential_for_another_key_is_refused_by_the_pairings_cell() {
    let (server, sponsor) = pair().await;
    let (_host, id) = server.detailed_across(1, &sponsor).await;
    let other = TestClient::generate().device_key();
    let body = approve(credential(
        &sponsor,
        &other,
        7,
        &server.cells[0],
        &packages(),
    ));
    let refused = decide(&server.cells[0], &sponsor, &id, body).await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    let identity = sponsor.identity.verifying_key().to_bytes();
    let agents = server.cells[0].state.store.agents_of(identity).await;
    assert!(agents.unwrap().is_empty());
    assert_eq!(
        state_on(&server.cells[1], &id).await,
        Some("detailed".to_owned())
    );
    server.stop().await;
}

#[tokio::test]
async fn a_sponsor_with_twenty_agents_spends_no_pairing_on_another_cell() {
    let (server, sponsor) = pair().await;
    let home = &server.cells[0];
    let now = home.clock.unix();
    for _ in 0..20 {
        let key: [u8; 32] = random_bytes(32).try_into().unwrap();
        let ends = u64::try_from(now + 86_400).unwrap();
        let agent = NewAgent {
            device: NewDeviceRow {
                device_id: DeviceId::new(&home.host).unwrap(),
                identity_key: sponsor.identity.verifying_key().to_bytes(),
                kind: DeviceKind::Agent,
                subject_key: key,
                credential: build_credential(2, &sponsor.identity, &key, ends),
                not_after: Some(now + 86_400),
            },
            key_packages: Vec::new(),
            token_selector: b64url(&random_bytes(12)),
            token_hash: random_bytes(32).try_into().unwrap(),
            rate_per_minute: 60,
        };
        home.state.store.agent_insert(agent, now).await.unwrap();
    }
    let (host, id) = server.detailed_across(1, &sponsor).await;
    let key = host.agent.device_key();
    let body = approve(credential(&sponsor, &key, 7, home, &packages()));
    let refused = decide(home, &sponsor, &id, body).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert_eq!(
        state_on(&server.cells[1], &id).await,
        Some("detailed".to_owned())
    );
    server.stop().await;
}

#[tokio::test]
async fn a_refusal_crosses_too() {
    let (server, sponsor) = pair().await;
    let (host, id) = server.detailed_across(1, &sponsor).await;
    let body = json!({"approve": false});
    let refused = decide(&server.cells[0], &sponsor, &id, body).await;
    assert_eq!(refused.status, StatusCode::NO_CONTENT);
    assert_eq!(
        host.wait(&server.cells[1], &id).await.json()["state"],
        "refused"
    );
    server.stop().await;
}

#[tokio::test]
async fn the_token_stays_on_the_pairings_cell() {
    let (server, sponsor) = pair().await;
    let (host, id) = server.detailed_across(1, &sponsor).await;
    let verdict = |device: &str, agent: &str| {
        let key = b64url(&host.agent.device_key());
        let reply = b64url(&random_bytes(64));
        json!({"device_id": device, "approve": true, "agent_id": agent,
            "agent_key": key, "reply": reply})
    };
    let put = |body: &Value| {
        let path = format!("/v1/cells/pairings/{id}/decision");
        let request = Request::put(path)
            .header(header::HOST, "c2.test")
            .header(header::CONTENT_TYPE, "application/json");
        request
            .body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap()
    };
    let agent_here = DeviceId::new("c1.test").unwrap().to_string();
    let agent_there = DeviceId::new("c2.test").unwrap().to_string();
    let device_there = DeviceId::new("c2.test").unwrap().to_string();
    let other = DeviceId::new("c1.test").unwrap().to_string();
    let (cells, me) = (&server.cells, sponsor.id());
    let unsigned = cells[1].send(put(&verdict(me, &agent_here))).await;
    assert_eq!(unsigned.status, StatusCode::FORBIDDEN);
    for (device, agent, status) in [
        (
            device_there.as_str(),
            agent_here.as_str(),
            StatusCode::FORBIDDEN,
        ),
        (me, agent_there.as_str(), StatusCode::FORBIDDEN),
        (other.as_str(), agent_here.as_str(), StatusCode::CONFLICT),
    ] {
        let signed = server.sign_as(0, 1, put(&verdict(device, agent))).await;
        let answered: TestResponse = cells[1].send(signed).await;
        assert_eq!(answered.status, status, "{device} {agent}");
    }
    let signed = server.sign_as(0, 1, put(&verdict(me, &agent_here))).await;
    let minted = cells[1].send(signed).await;
    assert_eq!(minted.status, StatusCode::OK);
    let minted = minted.json();
    let fields: Vec<&String> = minted.as_object().unwrap().keys().collect();
    assert_eq!(fields, ["agent_key", "token_hash", "token_selector"]);
    let token = host.wait(&cells[1], &id).await.json()["delivery_token"].clone();
    let token = token.as_str().unwrap().to_owned();
    assert!(token.contains(minted["token_selector"].as_str().unwrap()));
    server.stop().await;
}

#[tokio::test]
async fn nothing_of_the_sponsor_stays_on_the_pairings_cell() {
    let (server, sponsor) = pair().await;
    let (host, id) = server.detailed_across(1, &sponsor).await;
    let decided = approved(&server, &sponsor, &host, &id).await;
    server.advance(600 + 3600 + 1);
    flare_server::sweeper::run_once(&server.cells[1].state).await;
    assert_eq!(state_on(&server.cells[1], &id).await, None);
    let agent: DeviceId = decided["agent_id"].as_str().unwrap().parse().unwrap();
    let there = &server.cells[1].state.store;
    assert!(there.device_get(agent).await.unwrap().is_none());
    let identity = sponsor.identity.verifying_key().to_bytes();
    assert!(there.device_list(identity).await.unwrap().is_empty());
    server.stop().await;
}

#[tokio::test]
async fn an_agent_token_is_not_forwarded() {
    let (server, sponsor) = pair().await;
    let agent = server.pair_agent_across(1, &sponsor, 7).await;
    let creator = TestClient::new_account(&server.cells[1]).await;
    let group = TestGroup::create(&server.cells[1], &creator).await;
    let refused = server.cells[0]
        .send(send(&group.group_id, &agent.token))
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(
        refused.json()["detail"],
        "agent token not valid for this group"
    );
    assert!(kinds(&mailbox(&server.cells[1], &creator).await).is_empty());
    server.stop().await;
}

#[tokio::test]
async fn a_signing_agent_is_not_forwarded() {
    let (server, sponsor) = pair().await;
    let agent = server.pair_agent_across(1, &sponsor, 7).await;
    let host = TestHost::new();
    let (id, _code) = host.open(&server.cells[1]).await;
    let refused = answer(&server.cells[0], &agent.client, &id).await;
    assert_eq!(refused, StatusCode::FORBIDDEN);
    assert_eq!(
        state_on(&server.cells[1], &id).await,
        Some("waiting".to_owned())
    );
    server.stop().await;
}
