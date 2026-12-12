//! Receiving a hand-off (docs/guidelines/cells.md C11; keys.md K11): what
//! `cell_handoff` queues, for whom, once per key, and what it refuses. The
//! test signs as `cells[0]` and posts to `cells[1]`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::task::Poll;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use flare_server::address::GroupId;
use flare_server::api::delivery::cells::{Handoff, HandoffItem};
use flare_server::api::delivery::mailbox::ItemKind;
use flare_server::auth::extract::PeerCell;
use flare_server::cells::handoff;
use serde_json::{Value, json};
use support::client::{TestClient, b64url, random_bytes};
use support::group::{claimed_refs, kinds, mailbox};
use support::logs::capture;
use support::server::{HOSTS, TestServer, handed};
use support::stream::{next_line, stream};
use support::{TestResponse, key_package_ref};

const PATH: &str = "/v1/cells/handoffs";

/// A group homed on cell `i`.
fn group_on(i: usize) -> String {
    GroupId::new(HOSTS[i]).unwrap().to_string()
}

fn item(refs: &[String], kind: &str, bytes: &[u8]) -> Value {
    json!({"member_refs": refs, "kind": kind, "ciphertext": b64url(bytes)})
}

fn items(group: &str, items: Vec<Value>) -> Value {
    json!({"group_id": group, "items": items})
}

fn notice(group: &str, kind: &str, refs: &[String]) -> Value {
    json!({"group_id": group, "notice": {"kind": kind, "member_refs": refs}})
}

fn request(key: Option<&str>, body: &Value) -> Request<Body> {
    let mut request = Request::post(PATH).header(header::CONTENT_TYPE, "application/json");
    if let Some(key) = key {
        request = request.header("idempotency-key", key);
    }
    request
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap()
}

/// `body` signed by cell `from` and sent to cell `to` under `key`.
async fn post(
    server: &TestServer,
    (from, to): (usize, usize),
    key: &str,
    body: &Value,
) -> TestResponse {
    let signed = server.sign_as(from, to, request(Some(key), body)).await;
    server.cells[to].send(signed).await
}

/// Ben on cell 1 and a reference a claim handed out for his device.
async fn ben(server: &TestServer) -> (TestClient, String) {
    let ben = TestClient::new_account(&server.cells[1]).await;
    let refs = claimed_refs(&server.cells[1], &ben).await;
    (ben, refs[0].clone())
}

fn key() -> String {
    b64url(&random_bytes(16))
}

#[tokio::test]
async fn same_idempotency_key_is_applied_once() {
    let server = TestServer::start_pair().await;
    let (ben, reference) = ben(&server).await;
    let body = items(
        &group_on(0),
        vec![item(std::slice::from_ref(&reference), "welcome", b"w")],
    );
    let key = key();
    let first = post(&server, (0, 1), &key, &body).await;
    let again = post(&server, (0, 1), &key, &body).await;
    assert_eq!(first.status, StatusCode::ACCEPTED);
    assert_eq!(again.status, StatusCode::ACCEPTED);
    let members = json!({"members": [{"member_ref": reference, "device_id": ben.id()}]});
    assert_eq!(first.json(), members);
    assert_eq!(again.json(), members);
    assert_eq!(kinds(&mailbox(&server.cells[1], &ben).await), ["welcome"]);
    server.stop().await;
}

#[tokio::test]
async fn a_hand_off_wakes_an_open_stream() {
    let server = TestServer::start_pair().await;
    let pair = server.pair_in_group().await;
    let mut body = stream(&server.cells[1], &pair.ben, "").await;
    assert_eq!(next_line(&mut body).await["kind"], "welcome");
    let sent = support::server::message(&pair.group, b"woken");
    assert_eq!(
        server.cells[0].send(sent).await.status,
        StatusCode::ACCEPTED
    );
    server.settle().await;
    assert_eq!(next_line(&mut body).await["ciphertext"], b64url(b"woken"));
    server.stop().await;
}

#[tokio::test]
async fn a_hand_off_whose_request_is_dropped_still_wakes() {
    let server = TestServer::start_pair().await;
    let pair = server.pair_in_group().await;
    let mut body = stream(&server.cells[1], &pair.ben, "").await;
    assert_eq!(next_line(&mut body).await["kind"], "welcome");
    let handoff = Handoff {
        group_id: pair.group.group_id.clone(),
        items: vec![HandoffItem {
            member_refs: pair.ben_refs.clone(),
            kind: ItemKind::Message,
            ciphertext: b64url(b"dropped"),
        }],
        notice: None,
    };
    let from = PeerCell {
        host: HOSTS[0].to_owned(),
    };
    let state = &server.cells[1].state;
    let received = handoff::receive(state, &from, key(), handoff);
    let mut received = Box::pin(received);
    let first = std::future::poll_fn(|cx| Poll::Ready(received.as_mut().poll(cx))).await;
    assert!(first.is_pending());
    drop(received);
    assert_eq!(next_line(&mut body).await["ciphertext"], b64url(b"dropped"));
    server.stop().await;
}

#[tokio::test]
async fn unknown_member_ref_is_dropped_and_logged_without_content() {
    let (lines, _guard) = capture();
    let server = TestServer::start_pair().await;
    let (ben, _) = ben(&server).await;
    tracing::callsite::rebuild_interest_cache();
    let unknown = key_package_ref(&random_bytes(64), HOSTS[1]);
    let secret = random_bytes(48);
    let body = items(
        &group_on(0),
        vec![item(std::slice::from_ref(&unknown), "message", &secret)],
    );
    let answer = post(&server, (0, 1), &key(), &body).await;
    assert_eq!(answer.status, StatusCode::ACCEPTED);
    assert_eq!(answer.json(), json!({"members": []}));
    assert!(mailbox(&server.cells[1], &ben).await.is_empty());
    let text = lines.text();
    let logged: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|line: &Value| line["code"] == "handoff_unknown_member")
        .collect();
    assert_eq!(logged.len(), 1);
    assert_eq!(
        (logged[0]["count"].as_u64(), logged[0]["cell"].as_str()),
        (Some(1), Some(HOSTS[0]))
    );
    assert!(!text.contains(&unknown) && !text.contains(&b64url(&secret)));
    server.stop().await;
}

#[tokio::test]
async fn a_welcome_for_an_unclaimed_reference_is_dropped() {
    let server = TestServer::start_pair().await;
    let (ben, claimed) = ben(&server).await;
    let published = ben.publish_key_packages(&server.cells[1], 1).await;
    let unclaimed = key_package_ref(&published[0], HOSTS[1]);
    let group = group_on(0);
    let body = items(&group, vec![item(&[unclaimed], "welcome", b"w")]);
    let answer = post(&server, (0, 1), &key(), &body).await;
    assert_eq!(answer.status, StatusCode::ACCEPTED);
    assert_eq!(answer.json(), json!({"members": []}));
    assert!(mailbox(&server.cells[1], &ben).await.is_empty());
    // A reference serves one welcome (K11): another group's is dropped.
    let used = items(
        &group,
        vec![item(std::slice::from_ref(&claimed), "welcome", b"w")],
    );
    let first = post(&server, (0, 1), &key(), &used).await;
    assert_eq!(first.json()["members"].as_array().unwrap().len(), 1);
    let other = items(&group_on(0), vec![item(&[claimed], "welcome", b"w")]);
    let second = post(&server, (0, 1), &key(), &other).await;
    assert_eq!(second.json(), json!({"members": []}));
    assert_eq!(kinds(&mailbox(&server.cells[1], &ben).await), ["welcome"]);
    server.stop().await;
}

#[tokio::test]
async fn a_message_for_a_reference_no_welcome_reached_is_dropped() {
    let server = TestServer::start_pair().await;
    let (ben, reference) = ben(&server).await;
    let body = items(&group_on(0), vec![item(&[reference], "message", b"m")]);
    let answer = post(&server, (0, 1), &key(), &body).await;
    assert_eq!(answer.status, StatusCode::ACCEPTED);
    assert!(mailbox(&server.cells[1], &ben).await.is_empty());
    server.stop().await;
}

#[tokio::test]
async fn a_welcome_answers_the_devices_it_reached() {
    let server = TestServer::start_pair().await;
    let (ben, reference) = ben(&server).await;
    let unknown = key_package_ref(&random_bytes(64), HOSTS[1]);
    let refs = [reference.clone(), unknown];
    let body = items(&group_on(0), vec![item(&refs, "welcome", b"w")]);
    let answer = post(&server, (0, 1), &key(), &body).await;
    assert_eq!(answer.status, StatusCode::ACCEPTED);
    let members = json!({"members": [{"member_ref": reference, "device_id": ben.id()}]});
    assert_eq!(answer.json(), members);
    server.stop().await;
}

#[tokio::test]
async fn a_left_from_the_home_releases_the_reference() {
    let server = TestServer::start_pair().await;
    let (ben, reference) = ben(&server).await;
    let group = group_on(0);
    let refs = [reference];
    let welcomed = items(&group, vec![item(&refs, "welcome", b"w")]);
    assert_eq!(
        post(&server, (0, 1), &key(), &welcomed).await.status,
        StatusCode::ACCEPTED
    );
    assert_eq!(handed(&server.cells[1], &group), refs);
    let left = notice(&group, "left", &refs);
    assert_eq!(
        post(&server, (0, 1), &key(), &left).await.status,
        StatusCode::ACCEPTED
    );
    assert!(handed(&server.cells[1], &group).is_empty());
    let later = items(&group, vec![item(&refs, "message", b"m")]);
    assert_eq!(
        post(&server, (0, 1), &key(), &later).await.status,
        StatusCode::ACCEPTED
    );
    assert_eq!(kinds(&mailbox(&server.cells[1], &ben).await), ["welcome"]);
    server.stop().await;
}

#[tokio::test]
async fn handoff_for_group_homed_elsewhere_is_403() {
    let server = TestServer::start_pair().await;
    let (ben, reference) = ben(&server).await;
    let refs = [reference];
    // Items only from the group's home, and an agent's revocation only to it.
    let here = items(&group_on(1), vec![item(&refs, "welcome", b"w")]);
    let elsewhere = items(
        "abcdefghijklmnopqrstuvwxyz@c9.test",
        vec![item(&refs, "welcome", b"w")],
    );
    let revoked = notice(&group_on(0), "agent_revoked", &refs);
    for body in [here, elsewhere, revoked] {
        let answer = post(&server, (0, 1), &key(), &body).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{body}");
    }
    assert!(mailbox(&server.cells[1], &ben).await.is_empty());
    server.stop().await;
}

#[tokio::test]
async fn unsigned_handoff_is_403() {
    let server = TestServer::start_pair().await;
    let (ben, reference) = ben(&server).await;
    let body = items(&group_on(0), vec![item(&[reference], "welcome", b"w")]);
    let unsigned = server.cells[1].send(request(Some(&key()), &body)).await;
    assert_eq!(unsigned.status, StatusCode::FORBIDDEN);
    // Signed by cell 0 for its own host, and sent to cell 1.
    let (mut parts, bytes) = server
        .sign_as(0, 0, request(Some(&key()), &body))
        .await
        .into_parts();
    parts
        .headers
        .insert(header::HOST, HOSTS[1].parse().unwrap());
    let own = server.cells[1]
        .send(Request::from_parts(parts, bytes))
        .await;
    assert_eq!(own.status, StatusCode::FORBIDDEN);
    assert!(mailbox(&server.cells[1], &ben).await.is_empty());
    server.stop().await;
}

#[tokio::test]
async fn handoff_without_key_or_reference_is_422() {
    let server = TestServer::start_pair().await;
    let (ben, reference) = ben(&server).await;
    let group = group_on(0);
    let refs = [reference];
    let welcomed = items(&group, vec![item(&refs, "welcome", b"w")]);
    let keyless = server.sign_as(0, 1, request(None, &welcomed)).await;
    let keyless = server.cells[1].send(keyless).await;
    assert_eq!(keyless.status, StatusCode::UNPROCESSABLE_ENTITY);
    let mut both = welcomed.clone();
    both["notice"] = json!({"kind": "left", "member_refs": refs});
    let refused = [
        items(&group, vec![item(&[], "welcome", b"w")]),
        notice(&group, "left", &[]),
        json!({"group_id": group}),
        items(&group, vec![item(&refs, "request", b"r")]),
        both,
    ];
    for body in refused {
        let answer = post(&server, (0, 1), &key(), &body).await;
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    assert!(mailbox(&server.cells[1], &ben).await.is_empty());
    server.stop().await;
}
