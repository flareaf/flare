//! Who waits on whom in the outbox (docs/guidelines/cells.md C10): one
//! group's rows for a peer leave in order and no other group or peer waits
//! on them. The loop runs as `serve` runs it, against peers the test plays
//! that answer each hand-off a second late.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use axum::http::{Method, StatusCode};
use flare_server::api::delivery::mailbox::ItemKind;
use flare_server::cells::handoff;
use support::cells::{Answer, Asked, StubPeer, cell_listing};
use support::client::{TestClient, b64url, random_bytes};
use support::group::{TestGroup, welcome};
use support::server::outbox;
use support::{START, TestCell, key_package_ref};

const PATH: &str = "/v1/cells/handoffs";

/// A peer that takes a second to answer each hand-off.
async fn slow(host: &str, number: u8) -> StubPeer {
    let stub = StubPeer::start(host, number).await;
    let answer = Answer {
        delay: Some(Duration::from_secs(1)),
        ..Answer::accepted()
    };
    stub.answer(Method::POST, PATH, answer);
    stub
}

/// A group on `cell` with a member at `host`: its welcome is one row.
async fn group_at(cell: &TestCell, host: &str) -> TestGroup {
    let ana = TestClient::new_account(cell).await;
    let mut group = TestGroup::create(cell, &ana).await;
    let refs = [key_package_ref(&random_bytes(64), host)];
    let committed = group.commit(cell, vec![welcome(&refs, b"w")], &[]).await;
    assert_eq!(committed.status, StatusCode::OK, "{:?}", committed.body);
    group
}

/// `count` messages of `group`, a row each, put in as a send puts them.
async fn messages(cell: &TestCell, group: &TestGroup, count: usize) {
    for i in 0..count {
        let fanned = cell.state.store.fan_out(
            group.group_id.clone(),
            ItemKind::Message,
            random_bytes(16),
            "send:".to_owned(),
            b64url(&i.to_le_bytes()),
            START,
        );
        fanned.await.unwrap();
    }
}

/// Waits, at most `secs`, until `stub` accepted the hand-off under `key`.
async fn accepted_within(stub: &StubPeer, key: &str, secs: u64) {
    let taken = |asked: &Asked| asked.key.as_deref() == Some(key);
    let waited = tokio::time::timeout(Duration::from_secs(secs), async {
        while !stub.asked().iter().any(taken) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    waited.await.expect("the row within seconds");
}

/// The keys of `group`'s rows on `cell`, in order.
fn rows_of(cell: &TestCell, group: &TestGroup) -> Vec<String> {
    let rows = outbox(cell).into_iter();
    let ours = rows.filter(|row| row.body["group_id"] == group.group_id.as_str());
    ours.map(|row| row.key).collect()
}

#[tokio::test]
async fn one_groups_row_lands_while_another_waits_behind_a_slow_peer() {
    let stub = slow("c2.test", 1).await;
    let cell = cell_listing(&[stub.entry()], &[]).await;
    let busy = group_at(&cell, "c2.test").await;
    messages(&cell, &busy, 100).await;
    let quiet = group_at(&cell, "c2.test").await;
    let key = rows_of(&cell, &quiet)[0].clone();
    let running = tokio::spawn(handoff::run(cell.state.clone()));
    accepted_within(&stub, &key, 5).await;
    // One row at a time for the busy group: most of it still waits.
    assert!(rows_of(&cell, &busy).len() > 90);
    cell.state.closing.begin();
    running.await.unwrap();
}

#[tokio::test]
async fn a_peer_with_a_thousand_rows_due_delays_no_other_peer() {
    let busy_peer = slow("c2.test", 1).await;
    let other = StubPeer::start("c3.test", 2).await;
    other.answer(Method::POST, PATH, Answer::accepted());
    let cell = cell_listing(&[busy_peer.entry(), other.entry()], &[]).await;
    let busy = group_at(&cell, "c2.test").await;
    messages(&cell, &busy, 1000).await;
    let running = tokio::spawn(handoff::run(cell.state.clone()));
    // A row made for the other peer once the loop is running.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let late = group_at(&cell, "c3.test").await;
    handoff::kick(&cell.state);
    let key = rows_of(&cell, &late)[0].clone();
    accepted_within(&other, &key, 2).await;
    assert!(rows_of(&cell, &busy).len() > 990);
    cell.state.closing.begin();
    running.await.unwrap();
}
