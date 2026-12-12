//! Pairing an agent (docs/guidelines/agents.md A1 to A5): four legs from a
//! code to a token shown once, a long-poll that each leg wakes, and a
//! pairing that ends, frees its code and is swept.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use axum::http::{Method, StatusCode};
use flare_server::address::PairingId;
use flare_server::sweeper;
use serde_json::{Value, json};
use support::TestCell;
use support::agent::{
    TestHost, answer, approve, credential, decide, detailed, find, packages, wait,
};
use support::client::{TestClient, b64url, random_bytes};

/// The pairing's state in a 200.
fn state(response: &support::TestResponse) -> Value {
    assert_eq!(response.status, StatusCode::OK);
    response.json()["state"].clone()
}

/// An approval of the detailed pairing `id` by `sponsor`, for `host`'s key.
async fn approve_it(cell: &TestCell, sponsor: &TestClient, host: &TestHost, id: &str) -> Value {
    let key = host.agent.device_key();
    let body = approve(credential(sponsor, &key, 30, cell, &packages()));
    let decided = decide(cell, sponsor, id, body).await;
    assert_eq!(decided.status, StatusCode::OK);
    decided.json()
}

fn refuse() -> Value {
    json!({"approve": false})
}

async fn stored(cell: &TestCell, id: &str) -> flare_server::store::pairings::PairingRow {
    let id: PairingId = id.parse().unwrap();
    cell.state.store.pairing_get(id).await.unwrap().unwrap()
}

#[tokio::test]
async fn whole_pairing_registers_an_agent() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (host, id) = detailed(&cell, &sponsor).await;
    let agent = approve_it(&cell, &sponsor, &host, &id).await;
    let read = host.wait(&cell, &id).await;
    assert_eq!(state(&read), "approved");
    let pairing = read.json();
    assert!(pairing["reply"].is_string());
    assert!(
        pairing["delivery_token"]
            .as_str()
            .unwrap()
            .starts_with("flare_")
    );
    let agent_id = pairing["agent_id"].as_str().unwrap();
    assert!(agent_id.ends_with(&format!("@{}", cell.host)), "{agent_id}");
    assert_eq!(agent["agent_id"], agent_id);
    assert_eq!(agent["rate_per_minute"], 60);
    assert_eq!(agent["agent_key"], b64url(&host.agent.device_key()));
    let listed = sponsor.signed(&cell, Method::GET, "/v1/agents", None).await;
    assert_eq!(listed.json()[0]["agent_id"], agent_id);
    // Without the claim, nobody who holds the pairing id follows it to the
    // agent: the sponsor has the id from its decision.
    let unclaimed = wait(&cell, &id, None, None, None).await.json();
    assert_eq!(unclaimed["agent_id"], Value::Null);
    assert_eq!(unclaimed["delivery_token"], Value::Null);
}

/// The account's agents whose key is `key`.
async fn listed_with(cell: &TestCell, device: &TestClient, key: &[u8; 32]) -> Vec<Value> {
    let listed = device.signed(cell, Method::GET, "/v1/agents", None).await;
    assert_eq!(listed.status, StatusCode::OK);
    let agents = listed.json().as_array().unwrap().clone();
    agents
        .into_iter()
        .filter(|agent| agent["agent_key"] == b64url(key))
        .collect()
}

#[tokio::test]
async fn a_lost_decision_answer_is_recovered_by_the_agents_key() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (host, id) = detailed(&cell, &sponsor).await;
    let key = host.agent.device_key();
    let body = approve(credential(&sponsor, &key, 30, &cell, &packages()));
    // The answer is lost: the sponsor keeps only what it sent.
    assert_eq!(
        decide(&cell, &sponsor, &id, body.clone()).await.status,
        StatusCode::OK
    );
    let read = wait(&cell, &id, None, None, None).await.json();
    assert_eq!(read["state"], "approved");
    assert_eq!(read["reply"], body["reply"]);
    let found = listed_with(&cell, &sponsor, &key).await;
    assert_eq!(found.len(), 1);
    let claimed = host.wait(&cell, &id).await.json();
    assert_eq!(found[0]["agent_id"], claimed["agent_id"]);
    // The same decision again mints nothing: the pairing is decided.
    let again = decide(&cell, &sponsor, &id, body).await;
    assert_eq!(again.status, StatusCode::GONE);
    assert_eq!(again.json()["code"], "pairing_ended");
    let listed = sponsor.signed(&cell, Method::GET, "/v1/agents", None).await;
    assert_eq!(listed.json().as_array().unwrap().len(), 1);
    // Another account never sees it.
    let stranger = TestClient::new_account(&cell).await;
    assert!(listed_with(&cell, &stranger, &key).await.is_empty());

    // A refused pairing lists no agent for its key.
    let (refused_host, refused_id) = detailed(&cell, &sponsor).await;
    let refused_key = refused_host.agent.device_key();
    let answer = decide(&cell, &sponsor, &refused_id, refuse()).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let read = wait(&cell, &refused_id, None, None, None).await.json();
    assert_eq!(read["state"], "refused");
    assert!(listed_with(&cell, &sponsor, &refused_key).await.is_empty());
}

#[tokio::test]
async fn token_is_shown_once() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (host, id) = detailed(&cell, &sponsor).await;
    approve_it(&cell, &sponsor, &host, &id).await;
    assert!(host.wait(&cell, &id).await.json()["delivery_token"].is_string());
    let again = host.wait(&cell, &id).await;
    assert_eq!(state(&again), "approved");
    assert_eq!(again.json()["delivery_token"], Value::Null);
    assert_eq!(stored(&cell, &id).await.token_once, None);
}

#[tokio::test]
async fn sponsor_reading_without_the_claim_never_gets_the_token() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (host, id) = detailed(&cell, &sponsor).await;
    approve_it(&cell, &sponsor, &host, &id).await;
    let before = wait(&cell, &id, None, None, None).await;
    assert_eq!(before.json()["delivery_token"], Value::Null);
    // The read without the claim took nothing: the host still gets it.
    assert!(host.wait(&cell, &id).await.json()["delivery_token"].is_string());
    let after = wait(&cell, &id, None, None, None).await;
    assert_eq!(after.json()["delivery_token"], Value::Null);
}

#[tokio::test]
async fn wait_with_a_wrong_claim_is_403() {
    let cell = TestCell::start().await;
    let (id, _) = TestHost::new().open(&cell).await;
    let other = b64url(&random_bytes(32));
    for claim in [other.as_str(), "not base64!"] {
        let read = wait(&cell, &id, None, Some(claim), None).await;
        assert_eq!(read.status, StatusCode::FORBIDDEN, "{claim}");
    }
}

#[tokio::test]
async fn token_is_gone_at_expiry() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (host, id) = detailed(&cell, &sponsor).await;
    approve_it(&cell, &sponsor, &host, &id).await;
    // Unread, and a second one approved and never read at all.
    let (other_host, other) = detailed(&cell, &sponsor).await;
    approve_it(&cell, &sponsor, &other_host, &other).await;
    cell.advance(600);
    let late = host.wait(&cell, &id).await;
    assert_eq!(state(&late), "approved");
    assert_eq!(late.json()["delivery_token"], Value::Null);
    let row = stored(&cell, &id).await;
    assert_eq!((row.token_once, row.code_selector), (None, None));

    assert!(stored(&cell, &other).await.token_once.is_some());
    sweeper::run_once(&cell.state).await;
    assert_eq!(stored(&cell, &other).await.token_once, None);
}

#[tokio::test]
async fn wait_returns_at_once_when_the_state_differs_from_after() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let host = TestHost::new();
    let (id, _) = host.open(&cell).await;
    assert_eq!(answer(&cell, &sponsor, &id).await, StatusCode::NO_CONTENT);
    let read = wait(&cell, &id, Some("waiting"), None, Some(25)).await;
    assert_eq!(state(&read), "answered");
    assert!(!cell.state.pairings.is_open(&id));
}

/// A read parked after `after`, joined with `act` once it is parked: what
/// it answers, and that it answered within a second.
async fn woken<F: Future<Output = ()>>(cell: &TestCell, id: &str, after: &str, act: F) -> Value {
    let started = tokio::time::Instant::now();
    let acted = async {
        while !cell.state.pairings.is_open(&id.to_owned()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        act.await;
    };
    let (read, ()) = tokio::join!(wait(cell, id, Some(after), None, Some(25)), acted);
    assert!(started.elapsed() < Duration::from_secs(1));
    state(&read)
}

#[tokio::test(start_paused = true)]
async fn wait_is_woken_by_answer_details_and_decision() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let host = TestHost::new();
    let (id, _) = host.open(&cell).await;
    let answered = woken(&cell, &id, "waiting", async {
        assert_eq!(answer(&cell, &sponsor, &id).await, StatusCode::NO_CONTENT);
    });
    assert_eq!(answered.await, "answered");
    let detailed = woken(&cell, &id, "answered", async {
        let left = host.details(&cell, &id, b"sealed").await;
        assert_eq!(left.status, StatusCode::NO_CONTENT);
    });
    assert_eq!(detailed.await, "detailed");
    let approved = woken(&cell, &id, "detailed", async {
        approve_it(&cell, &sponsor, &host, &id).await;
    });
    assert_eq!(approved.await, "approved");
}

#[tokio::test(start_paused = true)]
async fn wait_times_out_in_the_same_state() {
    let cell = TestCell::start().await;
    let (id, _) = TestHost::new().open(&cell).await;
    let started = tokio::time::Instant::now();
    let read = wait(&cell, &id, None, None, Some(25)).await;
    assert_eq!(state(&read), "waiting");
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(25) && took < Duration::from_secs(26));
    assert!(!cell.state.pairings.is_open(&id));
}

#[tokio::test(start_paused = true)]
async fn wait_ends_when_the_server_stops() {
    let cell = TestCell::start().await;
    let (id, _) = TestHost::new().open(&cell).await;
    let stopped = woken(&cell, &id, "waiting", async {
        cell.state.closing.begin();
    });
    assert_eq!(stopped.await, "waiting");
}

#[tokio::test]
async fn refuse_answers_204_and_closes_the_code() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (host, id) = detailed(&cell, &sponsor).await;
    let refused = decide(&cell, &sponsor, &id, refuse()).await;
    assert_eq!(refused.status, StatusCode::NO_CONTENT);
    let read = host.wait(&cell, &id).await;
    assert_eq!(state(&read), "refused");
    assert_eq!(read.json()["code_selector"], "");
    assert_eq!(stored(&cell, &id).await.code_selector, None);
}

#[tokio::test]
async fn refuse_from_answered_is_allowed() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (id, code) = TestHost::new().open(&cell).await;
    assert_eq!(answer(&cell, &sponsor, &id).await, StatusCode::NO_CONTENT);
    let refused = decide(&cell, &sponsor, &id, refuse()).await;
    assert_eq!(refused.status, StatusCode::NO_CONTENT);
    assert_eq!(
        find(&cell, &sponsor, &code).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn expired_pairing_is_410_on_answer_details_and_decide_and_expired_on_wait() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let host = TestHost::new();
    let (waiting, _) = host.open(&cell).await;
    let (answered, _) = host.open(&cell).await;
    assert_eq!(
        answer(&cell, &sponsor, &answered).await,
        StatusCode::NO_CONTENT
    );
    let (late_host, detailed) = detailed(&cell, &sponsor).await;
    cell.advance(600);
    assert_eq!(answer(&cell, &sponsor, &waiting).await, StatusCode::GONE);
    let left = host.details(&cell, &answered, b"sealed").await;
    assert_eq!(left.status, StatusCode::GONE);
    let key = late_host.agent.device_key();
    let body = approve(credential(&sponsor, &key, 30, &cell, &packages()));
    assert_eq!(
        decide(&cell, &sponsor, &detailed, body).await.status,
        StatusCode::GONE
    );
    let read = wait(&cell, &waiting, None, None, Some(25)).await;
    assert_eq!(state(&read), "expired");
    assert_eq!(read.json()["code_selector"], "");
}

#[tokio::test]
async fn second_decision_is_410() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (host, id) = detailed(&cell, &sponsor).await;
    approve_it(&cell, &sponsor, &host, &id).await;
    assert_eq!(
        decide(&cell, &sponsor, &id, refuse()).await.status,
        StatusCode::GONE
    );
}

#[tokio::test]
async fn unknown_pairing_is_404() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let host = TestHost::new();
    let unknown = format!("aaaaaaaaaaaaaaaaaaaaaaaaaa@{}", cell.host);
    let elsewhere = "aaaaaaaaaaaaaaaaaaaaaaaaaa@elsewhere.test";
    for id in [unknown.as_str(), elsewhere, "not-a-pairing"] {
        assert_eq!(
            answer(&cell, &sponsor, id).await,
            StatusCode::NOT_FOUND,
            "{id}"
        );
        let left = host.details(&cell, id, b"sealed").await;
        assert_eq!(left.status, StatusCode::NOT_FOUND, "{id}");
        let decided = decide(&cell, &sponsor, id, refuse()).await;
        assert_eq!(decided.status, StatusCode::NOT_FOUND, "{id}");
        let read = wait(&cell, id, None, None, None).await;
        assert_eq!(read.status, StatusCode::NOT_FOUND, "{id}");
    }
}

#[tokio::test]
async fn unknown_or_answered_code_is_404() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let (id, code) = TestHost::new().open(&cell).await;
    let found = find(&cell, &sponsor, &code).await;
    assert_eq!(found.status, StatusCode::OK);
    assert_eq!(found.json()["pairing_id"], id);
    assert_eq!(answer(&cell, &sponsor, &id).await, StatusCode::NO_CONTENT);
    assert_eq!(
        find(&cell, &sponsor, &code).await.status,
        StatusCode::NOT_FOUND
    );
    let unknown = if code == "0999" { "0998" } else { "0999" };
    assert_eq!(
        find(&cell, &sponsor, unknown).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn two_open_pairings_get_different_codes() {
    let cell = TestCell::start().await;
    let (_, first) = TestHost::new().open(&cell).await;
    let (_, second) = TestHost::new().open(&cell).await;
    assert_ne!(first, second);
}

#[tokio::test]
async fn code_begins_with_the_cells_number() {
    let cell = TestCell::start().await;
    for _ in 0..5 {
        let (_, code) = TestHost::new().open(&cell).await;
        assert_eq!(code.len(), 4, "{code}");
        assert!(code.bytes().all(|byte| byte.is_ascii_digit()), "{code}");
        assert!(code.starts_with('0'), "{code}");
    }
}

#[tokio::test]
async fn sweeper_removes_pairings_that_ended_over_an_hour_ago() {
    let cell = TestCell::start().await;
    let (old, _) = TestHost::new().open(&cell).await;
    cell.advance(600 + 3600);
    let (new, _) = TestHost::new().open(&cell).await;
    cell.advance(1);
    let results = sweeper::run_once(&cell.state).await;
    let (_, swept) = results.iter().find(|(job, _)| *job == "pairings").unwrap();
    assert_eq!(*swept.as_ref().unwrap(), 1);
    let id: PairingId = old.parse().unwrap();
    assert!(cell.state.store.pairing_get(id).await.unwrap().is_none());
    assert_eq!(state(&wait(&cell, &new, None, None, None).await), "waiting");
    assert_eq!(
        wait(&cell, &old, None, None, None).await.status,
        StatusCode::NOT_FOUND
    );
}
