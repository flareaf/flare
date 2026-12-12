//! What the outbox learns and gives up (docs/guidelines/cells.md C10;
//! delivery.md D19, D20) against a peer the test plays: a welcome's
//! receipt says which references are members, from the peer's own devices
//! only, and one that cannot be read is asked for again; a row for a host
//! the peers file no longer lists is set aside at once; and past its cap
//! the outbox drops its oldest messages, never a welcome or a commit.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::{Method, StatusCode};
use ed25519_dalek::SigningKey;
use flare_server::address::DeviceId;
use flare_server::cells::handoff::drain_once;
use serde_json::{Value, json};
use support::cells::{Answer, StubPeer, cell_listing};
use support::client::{TestClient, b64url, random_bytes};
use support::group::{TestGroup, welcome};
use support::logs::capture;
use support::port::Reserved;
use support::server::{db, member_row, message, outbox};
use support::{START, TestCell, key_package_ref};

const PEER: &str = "c2.test";
const PATH: &str = "/v1/cells/handoffs";

/// A stub `PEER` that accepts every hand-off, and a cell that lists it.
async fn cell_and_stub() -> (TestCell, StubPeer) {
    let stub = StubPeer::start(PEER, 1).await;
    stub.answer(Method::POST, PATH, Answer::accepted());
    let cell = cell_listing(&[stub.entry()], &[]).await;
    (cell, stub)
}

/// A group on `cell` whose welcome names `count` references at `PEER`.
async fn welcomed(cell: &TestCell, count: usize) -> (TestGroup, Vec<String>) {
    let ana = TestClient::new_account(cell).await;
    let mut group = TestGroup::create(cell, &ana).await;
    let refs: Vec<String> = (0..count)
        .map(|_| key_package_ref(&random_bytes(64), PEER))
        .collect();
    let committed = group.commit(cell, vec![welcome(&refs, b"w")], &[]).await;
    assert_eq!(committed.status, StatusCode::OK, "{:?}", committed.body);
    (group, refs)
}

async fn drain(cell: &TestCell) -> u64 {
    drain_once(&cell.state).await.unwrap()
}

fn keys(cell: &TestCell) -> Vec<String> {
    outbox(cell).into_iter().map(|row| row.key).collect()
}

/// A receipt naming each `(member_ref, device_id)`.
fn receipt(members: &[(&str, &str)]) -> Answer {
    let members: Vec<Value> = members
        .iter()
        .map(|(member_ref, device_id)| json!({"member_ref": member_ref, "device_id": device_id}))
        .collect();
    Answer::json(StatusCode::ACCEPTED, json!({ "members": members }))
}

/// The lines of `text` with `code`.
fn coded(text: &str, code: &str) -> Vec<Value> {
    let lines = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap());
    lines.filter(|line| line["code"] == code).collect()
}

#[tokio::test]
async fn a_welcome_reference_the_receipt_does_not_name_leaves() {
    let (cell, _stub) = cell_and_stub().await;
    let (group, refs) = welcomed(&cell, 1).await;
    assert_eq!(drain(&cell).await, 1);
    let row = member_row(&cell, &group.group_id, &refs[0]).unwrap();
    assert_eq!((row.1, row.2), (None, Some(START)));
    // Nothing is handed to it again.
    let sent = cell.send(message(&group, b"after")).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    assert!(outbox(&cell).is_empty());
}

#[tokio::test]
async fn a_peer_reports_only_devices_homed_on_it() {
    let (cell, stub) = cell_and_stub().await;
    let (group, refs) = welcomed(&cell, 3).await;
    let own = DeviceId::new(PEER).unwrap().to_string();
    let elsewhere = DeviceId::new("c3.test").unwrap().to_string();
    let named = [
        (refs[0].as_str(), own.as_str()),
        (refs[1].as_str(), "not a device"),
        (refs[2].as_str(), elsewhere.as_str()),
    ];
    stub.answer(Method::POST, PATH, receipt(&named));
    assert_eq!(drain(&cell).await, 1);
    let device = |reference: &str| member_row(&cell, &group.group_id, reference).unwrap();
    assert_eq!(device(&refs[0]).1.as_deref(), Some(own.as_str()));
    assert_eq!((device(&refs[1]).1, device(&refs[2]).1), (None, None));
    // Each was named: none left.
    assert!(refs.iter().all(|reference| device(reference).2.is_none()));
}

#[tokio::test]
async fn an_unreadable_receipt_keeps_a_welcome_and_its_replay_records_the_device() {
    let (cell, stub) = cell_and_stub().await;
    let (group, refs) = welcomed(&cell, 1).await;
    let sent = cell.send(message(&group, b"m")).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    let (welcome_key, message_key) = (keys(&cell)[0].clone(), keys(&cell)[1].clone());
    let unreadable = || Answer::json(StatusCode::ACCEPTED, json!("not a receipt"));
    stub.answer_key(&welcome_key, unreadable());
    stub.answer_key(&message_key, unreadable());
    assert_eq!(drain(&cell).await, 0);
    assert_eq!(keys(&cell), [welcome_key.clone(), message_key]);
    assert_eq!(outbox(&cell)[0].attempts, 1);
    let device = DeviceId::new(PEER).unwrap().to_string();
    stub.answer_key(&welcome_key, receipt(&[(&refs[0], &device)]));
    cell.advance(2);
    // The welcome, then the message: a 202 is all a message needs.
    assert_eq!(drain(&cell).await, 2);
    assert!(outbox(&cell).is_empty());
    let row = member_row(&cell, &group.group_id, &refs[0]).unwrap();
    assert_eq!((row.1.as_deref(), row.2), (Some(device.as_str()), None));
}

#[tokio::test]
async fn a_head_for_a_host_not_in_the_peers_file_is_set_aside_at_once() {
    let (lines, _guard) = capture();
    let (cell, stub) = cell_and_stub().await;
    tracing::callsite::rebuild_interest_cache();
    let conn = rusqlite::Connection::open(&cell.state.config.db).unwrap();
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    let sql = "INSERT INTO outbox (peer_host, group_id, key, body, next_at, enqueued_at) \
               VALUES ('c9.test', ?1, 'k', X'7B7D', ?2, ?2)";
    conn.execute(sql, rusqlite::params![format!("g@{}", cell.host), START])
        .unwrap();
    assert_eq!(drain(&cell).await, 0);
    assert!(outbox(&cell).is_empty());
    assert!(stub.asked().is_empty());
    let aside = coded(&lines.text(), "handoff_set_aside");
    assert_eq!(aside.len(), 1);
    assert_eq!(
        (&aside[0]["cell"], &aside[0]["attempt"]),
        (&json!("c9.test"), &json!(1))
    );
}

#[tokio::test]
async fn past_its_cap_the_outbox_drops_its_oldest_messages_never_a_welcome_or_a_commit() {
    let (lines, _guard) = capture();
    let key = SigningKey::from_bytes(&random_bytes(32).try_into().unwrap());
    let away = Reserved::new().await;
    let url = format!("http://{}", away.addr());
    let entry = (PEER, key.verifying_key().to_bytes(), 1, Some(url.as_str()));
    let cap = [("FLARE_OUTBOX_MAX_BYTES", "6000".to_owned())];
    let cell = cell_listing(&[entry], &cap).await;
    tracing::callsite::rebuild_interest_cache();
    let (mut group, _) = welcomed(&cell, 1).await;
    let sent: Vec<Vec<u8>> = (0..6).map(|_| random_bytes(1000)).collect();
    for bytes in &sent {
        let answer = cell.send(message(&group, bytes)).await;
        assert_eq!(answer.status, StatusCode::ACCEPTED);
    }
    let committed = group.commit(&cell, Vec::new(), &[]).await;
    assert_eq!(committed.status, StatusCode::OK);
    let rows = outbox(&cell);
    let kinds: Vec<&Value> = rows
        .iter()
        .map(|row| &row.body["items"][0]["kind"])
        .collect();
    let kept = kinds.len() - 2;
    assert!((1..sent.len()).contains(&kept), "{kinds:?}");
    assert_eq!(
        (kinds[0], kinds[kept + 1]),
        (&json!("welcome"), &json!("commit"))
    );
    let messages: Vec<&Value> = rows[1..=kept]
        .iter()
        .map(|row| &row.body["items"][0]["ciphertext"])
        .collect();
    let newest: Vec<Value> = sent[sent.len() - kept..]
        .iter()
        .map(|bytes| json!(b64url(bytes)))
        .collect();
    assert_eq!(messages, newest.iter().collect::<Vec<_>>());
    let sql = "SELECT SUM(length(body)) FROM outbox";
    let held: i64 = db(&cell).query_row(sql, [], |row| row.get(0)).unwrap();
    assert!(held <= 6000, "{held}");
    let dropped = coded(&lines.text(), "handoff_dropped");
    assert!(dropped.iter().all(|line| line["cell"] == PEER));
    let count: u64 = dropped
        .iter()
        .map(|line| line["count"].as_u64().unwrap())
        .sum();
    assert_eq!(count, u64::try_from(sent.len() - kept).unwrap());
    // Back, the peer takes the rest, and nothing is counted as held.
    let stub = StubPeer::start_with(PEER, 1, key, away.listen().await);
    stub.answer(Method::POST, PATH, Answer::accepted());
    cell.advance(300);
    assert_eq!(drain(&cell).await, u64::try_from(rows.len()).unwrap());
    let sql = "SELECT COUNT(*) FROM outbox_held";
    let counts: i64 = db(&cell).query_row(sql, [], |row| row.get(0)).unwrap();
    assert_eq!(counts, 0);
}
