//! A mailbox's bounds on a cell (docs/guidelines/delivery.md D6, D19):
//! when a new item takes it past 64 MiB its oldest messages give way, then
//! anything else, and a reader behind them is told `reset`; what is
//! acknowledged, expired or removed gives its room back.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::{Method, StatusCode};
use flare_server::api::delivery::mailbox::ItemKind;
use flare_server::service;
use flare_server::store::mailbox::MAX_HELD_BYTES;
use flare_server::sweeper;
use serde_json::json;
use support::TestCell;
use support::client::TestClient;
use support::stream::{device_with, next_line, next_seqs, queue, resets, stream};

/// How many items of the largest size fill a mailbox exactly.
fn full(cell: &TestCell) -> usize {
    let size = i64::try_from(cell.state.config.max_message_bytes).unwrap();
    usize::try_from(MAX_HELD_BYTES / size).unwrap()
}

/// Queues `n` items of the largest size a message may be.
async fn fill(cell: &TestCell, mailbox_id: i64, n: usize) {
    let largest = vec![7u8; cell.state.config.max_message_bytes];
    for _ in 0..n {
        queue(cell, mailbox_id, &largest).await;
    }
}

/// The lowest and the next number the mailbox holds.
async fn held(cell: &TestCell, mailbox_id: i64) -> (Option<u64>, u64) {
    let held = cell.state.store.held(mailbox_id).await.unwrap();
    (held.oldest, held.next)
}

async fn ack(cell: &TestCell, client: &TestClient, through: u64) {
    let body = json!({"through_seq": through});
    let acked = client
        .signed(cell, Method::POST, "/v1/mailbox/acks", Some(body))
        .await;
    assert_eq!(acked.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_full_mailbox_gives_up_its_oldest_items() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 0).await;
    let n = full(&cell);
    fill(&cell, mailbox_id, n).await;
    // Exactly at the bound: everything is still there.
    let at_bound = u64::try_from(n).unwrap() + 1;
    assert_eq!(held(&cell, mailbox_id).await, (Some(1), at_bound));
    // One more, and the oldest makes room for it.
    queue(&cell, mailbox_id, b"one more").await;
    assert_eq!(held(&cell, mailbox_id).await, (Some(2), at_bound + 1));
    // A reader that had not reached it is told so, then reads from what is
    // held.
    let mut body = stream(&cell, &client, "?since_seq=0&follow=false").await;
    resets(&mut body).await;
    assert_eq!(next_seqs(&mut body, 1).await, [2]);
}

#[tokio::test]
async fn an_open_stream_is_told_reset_before_a_gap() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 0).await;
    let mut body = stream(&cell, &client, "").await;
    queue(&cell, mailbox_id, b"one").await;
    assert_eq!(next_seqs(&mut body, 1).await, [1]);
    // Two more land without a wake and are gone before the stream reads
    // them, as a full mailbox's oldest are.
    for bytes in [b"two", b"tri"] {
        let store = &cell.state.store;
        let queued = store.enqueue(mailbox_id, ItemKind::Message, None, bytes.to_vec(), 0);
        queued.await.unwrap();
    }
    assert_eq!(cell.state.store.ack(mailbox_id, 2).await.unwrap(), 2);
    queue(&cell, mailbox_id, b"four").await;
    resets(&mut body).await;
    assert_eq!(next_seqs(&mut body, 2).await, [3, 4]);
}

#[tokio::test]
async fn a_flood_keeps_the_commits() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 0).await;
    let (kind, bytes) = (ItemKind::Commit, b"commit".to_vec());
    let committed = service::mailbox::enqueue(&cell.state, mailbox_id, kind, None, bytes);
    assert_eq!(committed.await.unwrap(), 1);
    // A full mailbox's worth of messages after it: the first of them goes,
    // and the commit, older still, stays.
    fill(&cell, mailbox_id, full(&cell)).await;
    let mut body = stream(&cell, &client, "?since_seq=0&follow=false").await;
    let first = next_line(&mut body).await;
    assert_eq!(
        (first["seq"].as_u64(), &first["kind"]),
        (Some(1), &json!("commit"))
    );
    resets(&mut body).await;
    assert_eq!(next_seqs(&mut body, 1).await, [3]);
}

#[tokio::test]
async fn acknowledged_items_give_their_room_back() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 0).await;
    let n = full(&cell);
    fill(&cell, mailbox_id, n).await;
    ack(&cell, &client, 1).await;
    // The acknowledged item's room is free: the next one deletes nothing.
    queue(&cell, mailbox_id, b"fits").await;
    let next = u64::try_from(n).unwrap() + 2;
    assert_eq!(held(&cell, mailbox_id).await, (Some(2), next));
}

#[tokio::test]
async fn expired_items_give_their_room_back() {
    let cell = TestCell::start().await;
    let (_client, mailbox_id) = device_with(&cell, 0).await;
    let n = full(&cell);
    fill(&cell, mailbox_id, n).await;
    cell.advance(31 * 86_400);
    let results = sweeper::run_once(&cell.state).await;
    let swept = results.into_iter().find(|(job, _)| *job == "mailbox_items");
    assert_eq!(swept.unwrap().1.unwrap(), u64::try_from(n).unwrap());
    // A full mailbox's worth again, and nothing of it is given up.
    fill(&cell, mailbox_id, n).await;
    let first = u64::try_from(n).unwrap() + 1;
    assert_eq!(held(&cell, mailbox_id).await, (Some(first), 2 * first - 1));
}
