//! Ring 8: two cells of one server (docs/guidelines/cells.md C1-C11; ARCHITECTURE.md §9).
//!
//! Ana lives on `c1.test` (cell 0, the directory), Ben on `c2.test` (cell 1).
//! Every client talks to its own cell; what crosses, crosses between cells.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ed25519_dalek::{Signature, VerifyingKey};
use flare_server::auth::tokens::unb64;
use flare_server::keylog::log;
use serde_json::Value;
use support::client::{Signing, TestClient, b64url, random_bytes};
use support::group::{TestGroup, claimed_refs, welcome};
use support::server::{HOSTS, Pair, TestServer, outbox};
use support::stream::{MAILBOX, next_line, open, stream};
use support::{TestCell, TestResponse, key_package_ref};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// The cell `client`'s requests go to: the one its address names.
fn home<'a>(server: &'a TestServer, client: &TestClient) -> &'a TestCell {
    &server.cells[server.home_of(client)]
}

/// A message sent with `bearer`, a delivery or an agent token.
fn send(group_id: &str, bearer: &str, bytes: &[u8]) -> Request<Body> {
    let request = Request::post(format!("/v1/groups/{group_id}/messages"))
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .header(header::CONTENT_TYPE, "message/mls")
        .header("idempotency-key", b64url(&random_bytes(12)));
    request.body(Body::from(bytes.to_vec())).unwrap()
}

async fn member_sends(cell: &TestCell, group: &TestGroup, bytes: &[u8]) -> StatusCode {
    cell.send(send(&group.group_id, &group.bearer(), bytes))
        .await
        .status
}

/// How many items of `kind` in `lines` carry `bytes`.
fn held(lines: &[Value], kind: &str, bytes: &[u8]) -> usize {
    let text = b64url(bytes);
    let found = lines.iter().filter(|line| line["kind"] == kind);
    found.filter(|line| line["ciphertext"] == text).count()
}

async fn get(cell: &TestCell, path: &str) -> TestResponse {
    let request = Request::get(path).header(header::HOST, &cell.host);
    cell.send(request.body(Body::empty()).unwrap()).await
}

#[tokio::test]
async fn message_crosses_from_cell_1_to_cell_2() {
    let server = TestServer::start_pair().await;
    let Pair {
        ana, ben, group, ..
    } = server.pair_in_group().await;
    let sent = member_sends(home(&server, &ana), &group, b"to ben").await;
    assert_eq!(sent, StatusCode::ACCEPTED);
    server.settle().await;
    let lines = server.drain_mailbox(1, &ben).await;
    assert_eq!(held(&lines, "message", b"to ben"), 1);
    server.stop().await;
}

#[tokio::test]
async fn message_crosses_from_cell_2_to_cell_1() {
    let server = TestServer::start_pair().await;
    let Pair {
        ana, ben, group, ..
    } = server.pair_in_group().await;
    let sent = member_sends(home(&server, &ben), &group, b"to ana").await;
    assert_eq!(sent, StatusCode::ACCEPTED);
    let lines = server.drain_mailbox(0, &ana).await;
    assert_eq!(held(&lines, "message", b"to ana"), 1);
    server.settle().await;
    let lines = server.drain_mailbox(1, &ben).await;
    assert_eq!(held(&lines, "message", b"to ana"), 1);
    server.stop().await;
}

#[tokio::test]
async fn a_device_is_served_only_by_its_own_cell() {
    let server = TestServer::start_pair().await;
    let ben = TestClient::new_account(&server.cells[1]).await;
    let other = &server.cells[0];
    // Signed for `c1.test`: no such device there.
    let read = open(other, &ben, "?follow=false").await;
    assert_eq!(read.status(), StatusCode::UNAUTHORIZED);
    // Signed for `c2.test`, its own cell, and sent to `c1.test`.
    let nonce = ben.nonce(other).await;
    let with = Signing {
        keyid: ben.id(),
        nonce: &nonce,
        created: other.clock.unix(),
    };
    let path = format!("{MAILBOX}?follow=false");
    let mut request = ben.request(&server.cells[1], Method::GET, &path, None, &with);
    let host = other.host.parse().unwrap();
    request.headers_mut().insert(header::HOST, host);
    assert_eq!(other.send(request).await.status, StatusCode::UNAUTHORIZED);
    server.stop().await;
}

#[tokio::test]
async fn home_orders_commits_from_both_cells() {
    let server = TestServer::start_pair().await;
    let Pair {
        ana, ben, group, ..
    } = server.pair_in_group().await;
    let (ana_body, _) = group.commit_body(Vec::new(), &[]);
    let (ben_body, _) = group.commit_body(Vec::new(), &[]);
    let request = |body: &Value| group.commit_request(&b64url(&random_bytes(16)), body);
    let (from_ana, from_ben) = tokio::join!(
        home(&server, &ana).send(request(&ana_body)),
        home(&server, &ben).send(request(&ben_body)),
    );
    let mut statuses = [from_ana.status, from_ben.status];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
    let (won, lost) = if from_ana.status == StatusCode::OK {
        (&ana_body, &ben_body)
    } else {
        (&ben_body, &ana_body)
    };
    let bytes = |body: &Value| unb64(body["commit"].as_str().unwrap()).unwrap();
    server.settle().await;
    for (i, client) in [(0, &ana), (1, &ben)] {
        let lines = server.drain_mailbox(i, client).await;
        assert_eq!(held(&lines, "commit", &bytes(won)), 1, "cell {i}");
        assert_eq!(held(&lines, "commit", &bytes(lost)), 0, "cell {i}");
    }
    server.stop().await;
}

#[tokio::test]
async fn removed_member_on_other_cell_stops_receiving() {
    let server = TestServer::start_pair().await;
    let Pair {
        ana,
        ben,
        ben_refs,
        mut group,
    } = server.pair_in_group().await;
    let old = group.clone();
    let removed = group.remove(home(&server, &ana), &ben_refs).await;
    assert_eq!(removed.status, StatusCode::OK);
    let sent = member_sends(home(&server, &ana), &group, b"after ben").await;
    assert_eq!(sent, StatusCode::ACCEPTED);
    server.settle().await;
    let lines = server.drain_mailbox(1, &ben).await;
    assert_eq!(held(&lines, "message", b"after ben"), 0);
    let stale = member_sends(home(&server, &ben), &old, b"late").await;
    assert_eq!(stale, StatusCode::CONFLICT);
    let again = group.commit(home(&server, &ana), Vec::new(), &[]).await;
    assert_eq!(again.status, StatusCode::OK);
    let gone = member_sends(home(&server, &ben), &old, b"later").await;
    assert_eq!(gone, StatusCode::UNAUTHORIZED);
    server.stop().await;
}

#[tokio::test]
async fn directory_records_both_homes() {
    let server = TestServer::start_pair().await;
    let ana = TestClient::new_account(&server.cells[0]).await;
    let ben = TestClient::new_account(&server.cells[1]).await;
    for (client, host) in [(&ana, HOSTS[0]), (&ben, HOSTS[1])] {
        let key = b64url(client.identity.verifying_key().as_bytes());
        let request = Request::get(format!("/v1/cells/homes/{key}")).body(Body::empty());
        let signed = server.sign_as(1, 0, request.unwrap()).await;
        let found = server.cells[0].send(signed).await;
        assert_eq!(found.status, StatusCode::OK, "{:?}", found.body);
        assert_eq!(found.json()["home"], host);
    }
    server.advance(log::SETTLE_SECS);
    let head = get(&server.cells[0], "/v1/key-log/head").await.json();
    // The key leaf, then the two accounts.
    assert_eq!(head["size"], 3);
    let through = get(&server.cells[1], "/v1/key-log/head").await;
    assert_eq!(through.status, StatusCode::OK);
    let through = through.json();
    assert_eq!(through, head);
    let info = get(&server.cells[0], "/v1/cell").await.json();
    let key = unb64(info["public_key"].as_str().unwrap()).unwrap();
    let key = VerifyingKey::from_bytes(&key.try_into().unwrap()).unwrap();
    let as_of = OffsetDateTime::parse(through["as_of"].as_str().unwrap(), &Rfc3339).unwrap();
    let root = unb64(through["root"].as_str().unwrap()).unwrap();
    let seconds = u64::try_from(as_of.unix_timestamp()).unwrap();
    let message = log::head_message(3, &root.try_into().unwrap(), seconds);
    let signature = unb64(through["signature"].as_str().unwrap()).unwrap();
    let signature = Signature::from_bytes(&signature.try_into().unwrap());
    key.verify_strict(&message, &signature).unwrap();
    server.stop().await;
}

#[tokio::test]
async fn home_keeps_serving_local_group_with_peer_stopped() {
    let mut server = TestServer::start_pair().await;
    let Pair { ana, .. } = server.pair_in_group().await;
    server.stop_cell(1).await;
    let cell = home(&server, &ana);
    let carl = TestClient::new_account(cell).await;
    let mut local = TestGroup::create(cell, &ana).await;
    let added = local.add(cell, &[&carl]).await;
    assert_eq!(added.status, StatusCode::OK, "{:?}", added.body);
    let mut body = stream(cell, &carl, "?follow=true").await;
    assert_eq!(next_line(&mut body).await["kind"], "welcome");
    assert_eq!(
        member_sends(cell, &local, b"here").await,
        StatusCode::ACCEPTED
    );
    let line = next_line(&mut body).await;
    assert_eq!(
        (&line["kind"], &line["ciphertext"]),
        (&"message".into(), &b64url(b"here").into())
    );
    drop(body);
    server.stop().await;
}

#[tokio::test]
async fn mixed_group_accepts_sends_while_peer_is_stopped() {
    let mut server = TestServer::start_pair().await;
    let Pair {
        ana, ben, group, ..
    } = server.pair_in_group().await;
    server.stop_cell(1).await;
    let sent = member_sends(home(&server, &ana), &group, b"meanwhile").await;
    assert_eq!(sent, StatusCode::ACCEPTED);
    let lines = server.drain_mailbox(0, &ana).await;
    assert_eq!(held(&lines, "message", b"meanwhile"), 1);
    server.settle().await;
    assert_eq!(outbox(&server.cells[0]).len(), 1);
    server.start_cell(1).await;
    server.advance(2);
    server.settle().await;
    assert!(outbox(&server.cells[0]).is_empty());
    let lines = server.drain_mailbox(1, &ben).await;
    assert_eq!(held(&lines, "message", b"meanwhile"), 1);
    server.stop().await;
}

#[tokio::test]
async fn other_cell_keeps_serving_its_own_groups_with_home_cell_stopped() {
    let mut server = TestServer::start_pair().await;
    let Pair { ben, group, .. } = server.pair_in_group().await;
    let cell = home(&server, &ben);
    let dan = TestClient::new_account(cell).await;
    server.stop_cell(0).await;
    let cell = home(&server, &ben);
    let mut local = TestGroup::create(cell, &ben).await;
    let added = local.add(cell, &[&dan]).await;
    assert_eq!(added.status, StatusCode::OK, "{:?}", added.body);
    assert_eq!(
        member_sends(cell, &local, b"ours").await,
        StatusCode::ACCEPTED
    );
    let lines = server.drain_mailbox(1, &dan).await;
    assert_eq!(held(&lines, "message", b"ours"), 1);
    let away = member_sends(cell, &group, b"theirs").await;
    assert_eq!(away, StatusCode::SERVICE_UNAVAILABLE);
    server.stop().await;
}

#[tokio::test]
async fn new_account_waits_while_directory_is_stopped() {
    let mut server = TestServer::start_pair().await;
    server.stop_cell(0).await;
    let client = TestClient::generate();
    let body = client.account_body();
    let made = client.register(&server.cells[1], "/v1/accounts", &body);
    assert_eq!(made.await.status, StatusCode::SERVICE_UNAVAILABLE);
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    for path in ["/v1/handles/ana", "/v1/key-log/head"] {
        assert_eq!(
            get(&server.cells[1], path).await.status,
            unavailable,
            "{path}"
        );
    }
    server.start_cell(0).await;
    // A 201, not a conflict: the refused attempt left no account.
    let made = client.register(&server.cells[1], "/v1/accounts", &body);
    assert_eq!(made.await.status, StatusCode::CREATED);
    server.stop().await;
}

#[tokio::test]
async fn an_agent_paired_through_the_other_cell_speaks_in_groups_on_both() {
    let server = TestServer::start_pair().await;
    let Pair {
        ana,
        ben,
        mut group,
        ..
    } = server.pair_in_group().await;
    let agent = server.pair_agent_across(1, &ana, 30).await;
    assert!(agent.agent_id.ends_with(&format!("@{}", HOSTS[0])));
    let agent_ref = |bytes: &Vec<u8>| key_package_ref(bytes, HOSTS[0]);
    let agent_refs: Vec<String> = agent.key_packages.iter().map(agent_ref).collect();
    let shared = vec![welcome(&agent_refs[..1], &random_bytes(64))];
    let added = group.commit(home(&server, &ana), shared, &[]).await;
    assert_eq!(added.status, StatusCode::OK, "{:?}", added.body);
    let bens = home(&server, &ben);
    let mut own = TestGroup::create(bens, &ben).await;
    let mut refs = claimed_refs(home(&server, &ana), &ana).await;
    refs.push(agent_refs[1].clone());
    let added = own
        .commit(bens, vec![welcome(&refs, &random_bytes(64))], &[])
        .await;
    assert_eq!(added.status, StatusCode::OK, "{:?}", added.body);
    server.settle().await;
    let agents = home(&server, &agent.client);
    assert_eq!(agents.host, HOSTS[0]);
    let speaks = |group: &TestGroup, bytes: &'static [u8]| {
        agents.send(send(&group.group_id, &agent.token, bytes))
    };
    assert_eq!(
        speaks(&group, b"in shared").await.status,
        StatusCode::ACCEPTED
    );
    assert_eq!(speaks(&own, b"in bens").await.status, StatusCode::ACCEPTED);
    server.settle().await;
    for (i, client) in [(0, &ana), (1, &ben)] {
        let lines = server.drain_mailbox(i, client).await;
        assert_eq!(held(&lines, "message", b"in shared"), 1, "cell {i}");
        assert_eq!(held(&lines, "message", b"in bens"), 1, "cell {i}");
    }
    let removed = own.remove(bens, &agent_refs[1..]).await;
    assert_eq!(removed.status, StatusCode::OK, "{:?}", removed.body);
    server.settle().await;
    assert_eq!(speaks(&own, b"no more").await.status, StatusCode::FORBIDDEN);
    assert_eq!(speaks(&group, b"still").await.status, StatusCode::ACCEPTED);
    server.stop().await;
}
