//! Sending to members on another cell (docs/guidelines/cells.md C9, C10;
//! delivery.md D1): what a send or a commit accepts for them enters the
//! outbox in its transaction, and leaves once, in order.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::StatusCode;
use flare_server::cells::handoff::drain_once;
use serde_json::Value;
use support::client::{TestClient, b64url, random_bytes};
use support::group::{TestGroup, claimed_refs, kinds, welcome};
use support::key_package_ref;
use support::server::{HOSTS, TestServer, member_row, message, outbox};

/// The ciphertext of each item of `kind` in `lines`.
fn of_kind(lines: &[Value], kind: &str) -> Vec<String> {
    let found = lines.iter().filter(|line| line["kind"] == kind);
    found
        .map(|line| line["ciphertext"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn message_reaches_mailbox_on_other_cell() {
    let server = TestServer::start_pair().await;
    let pair = server.pair_in_group().await;
    let sent = server.cells[0].send(message(&pair.group, b"hello")).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    assert_eq!(drain_once(&server.cells[0].state).await.unwrap(), 1);
    let lines = server.drain_mailbox(1, &pair.ben).await;
    assert_eq!(kinds(&lines), ["welcome", "message"]);
    assert_eq!(of_kind(&lines, "message"), [b64url(b"hello")]);
    server.stop().await;
}

#[tokio::test]
async fn welcome_for_member_on_other_cell_goes_through_outbox() {
    let server = TestServer::start_pair().await;
    let ana = TestClient::new_account(&server.cells[0]).await;
    let ben = TestClient::new_account(&server.cells[1]).await;
    let mut group = TestGroup::create(&server.cells[0], &ana).await;
    let refs = claimed_refs(&server.cells[1], &ben).await;
    let bytes = random_bytes(64);
    let committed = group
        .commit(&server.cells[0], vec![welcome(&refs, &bytes)], &[])
        .await;
    assert_eq!(committed.status, StatusCode::OK);
    let row = member_row(&server.cells[0], &group.group_id, &refs[0]).unwrap();
    assert_eq!(row, (Some(HOSTS[1].to_owned()), None, None, None));
    assert!(server.drain_mailbox(1, &ben).await.is_empty());
    assert_eq!(drain_once(&server.cells[0].state).await.unwrap(), 1);
    let lines = server.drain_mailbox(1, &ben).await;
    assert_eq!(of_kind(&lines, "welcome"), [b64url(&bytes)]);
    let row = member_row(&server.cells[0], &group.group_id, &refs[0]).unwrap();
    assert_eq!(row.1.as_deref(), Some(ben.id()));
    assert!(outbox(&server.cells[0]).is_empty());
    server.stop().await;
}

#[tokio::test]
async fn one_welcome_reaches_devices_on_both_cells() {
    let server = TestServer::start_pair().await;
    let (here, there) = (&server.cells[0], &server.cells[1]);
    let ana = TestClient::new_account(here).await;
    let carl = TestClient::new_account(here).await;
    let ben = TestClient::new_account(there).await;
    let ben_too = ben.add_device(there).await;
    let mut group = TestGroup::create(here, &ana).await;
    let mut refs = claimed_refs(here, &carl).await;
    // One reference of each of Ben's devices, then a second of one of them.
    ben_too.publish_key_packages(there, 1).await;
    let first = claimed_refs(there, &ben).await;
    assert_eq!(first.len(), 2);
    let second = claimed_refs(there, &ben).await;
    refs.extend(first);
    refs.push(second[0].clone());
    let bytes = random_bytes(96);
    let committed = group.commit(here, vec![welcome(&refs, &bytes)], &[]).await;
    assert_eq!(committed.status, StatusCode::OK);
    let rows = outbox(here);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].peer_host, HOSTS[1]);
    let body = rows[0].body.to_string();
    assert_eq!(body.matches(&b64url(&bytes)).count(), 1);
    assert_eq!(
        rows[0].body["items"][0]["member_refs"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    server.settle().await;
    for (cell, client) in [(0, &carl), (1, &ben), (1, &ben_too)] {
        let lines = server.drain_mailbox(cell, client).await;
        assert_eq!(of_kind(&lines, "welcome"), [b64url(&bytes)]);
    }
    server.stop().await;
}

#[tokio::test]
async fn welcome_for_unknown_host_is_422() {
    let server = TestServer::start_pair().await;
    let ana = TestClient::new_account(&server.cells[0]).await;
    let ben = TestClient::new_account(&server.cells[1]).await;
    let mut group = TestGroup::create(&server.cells[0], &ana).await;
    let mut refs = claimed_refs(&server.cells[1], &ben).await;
    refs.push(key_package_ref(&random_bytes(64), "elsewhere.test"));
    let welcomes = vec![welcome(&refs, &random_bytes(64))];
    let refused = group.commit(&server.cells[0], welcomes, &[]).await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(outbox(&server.cells[0]).is_empty());
    assert!(outbox(&server.cells[1]).is_empty());
    assert!(server.drain_mailbox(0, &ana).await.is_empty());
    assert!(server.drain_mailbox(1, &ben).await.is_empty());
    server.stop().await;
}

#[tokio::test]
async fn peer_down_then_up_delivers_exactly_once() {
    let mut server = TestServer::start_pair().await;
    let pair = server.pair_in_group().await;
    server.stop_cell(1).await;
    let sent = server.cells[0].send(message(&pair.group, b"later")).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    assert_eq!(drain_once(&server.cells[0].state).await.unwrap(), 0);
    let rows = outbox(&server.cells[0]);
    assert_eq!((rows.len(), rows[0].attempts), (1, 1));
    server.advance(2);
    server.start_cell(1).await;
    assert_eq!(drain_once(&server.cells[0].state).await.unwrap(), 1);
    assert_eq!(drain_once(&server.cells[0].state).await.unwrap(), 0);
    let lines = server.drain_mailbox(1, &pair.ben).await;
    assert_eq!(of_kind(&lines, "message"), [b64url(b"later")]);
    server.stop().await;
}

#[tokio::test]
async fn rows_for_one_peer_leave_in_order() {
    let mut server = TestServer::start_pair().await;
    let pair = server.pair_in_group().await;
    server.stop_cell(1).await;
    let sent: Vec<Vec<u8>> = (0..3).map(|_| random_bytes(32)).collect();
    for bytes in &sent {
        let answer = server.cells[0].send(message(&pair.group, bytes)).await;
        assert_eq!(answer.status, StatusCode::ACCEPTED);
    }
    assert_eq!(drain_once(&server.cells[0].state).await.unwrap(), 0);
    server.advance(2);
    server.start_cell(1).await;
    server.settle().await;
    let lines = server.drain_mailbox(1, &pair.ben).await;
    let messages: Vec<&Value> = lines.iter().filter(|l| l["kind"] == "message").collect();
    let seqs: Vec<u64> = messages
        .iter()
        .map(|l| l["seq"].as_u64().unwrap())
        .collect();
    assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]));
    let expected: Vec<String> = sent.iter().map(|bytes| b64url(bytes)).collect();
    assert_eq!(of_kind(&lines, "message"), expected);
    server.stop().await;
}

#[tokio::test]
async fn a_member_is_reached_after_its_key_package_row_is_gone() {
    let server = TestServer::start_pair().await;
    let pair = server.pair_in_group().await;
    server.advance(31 * 86_400);
    flare_server::sweeper::run_once(&server.cells[1].state).await;
    let sent = server.cells[0].send(message(&pair.group, b"still")).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    server.settle().await;
    let lines = server.drain_mailbox(1, &pair.ben).await;
    assert_eq!(of_kind(&lines, "message"), [b64url(b"still")]);
    server.stop().await;
}

#[tokio::test]
async fn local_only_group_writes_no_outbox_row() {
    let server = TestServer::start_pair().await;
    let ana = TestClient::new_account(&server.cells[0]).await;
    let carl = TestClient::new_account(&server.cells[0]).await;
    let mut group = TestGroup::create(&server.cells[0], &ana).await;
    assert_eq!(
        group.add(&server.cells[0], &[&carl]).await.status,
        StatusCode::OK
    );
    let sent = server.cells[0].send(message(&group, b"local")).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    assert!(outbox(&server.cells[0]).is_empty());
    let lines = server.drain_mailbox(0, &carl).await;
    assert_eq!(of_kind(&lines, "message"), [b64url(b"local")]);
    server.stop().await;
}
