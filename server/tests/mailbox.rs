//! Mailbox storage and the sweeper (docs/guidelines/delivery.md D1, D2, D3):
//! one gapless sequence per mailbox, acknowledged means deleted, old items
//! and ended nonces go in a sweep, and a job that fails stops no other.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::{Method, StatusCode};
use flare_server::api::delivery::mailbox::ItemKind;
use flare_server::error::{ApiError, ApiResult};
use flare_server::state::AppState;
use flare_server::store::StoreError;
use flare_server::store::mailbox::{Held, MailboxItem, Page};
use flare_server::sweeper::{self, BoxFuture, Job};
use serde_json::json;
use support::TestCell;
use support::client::{TestClient, post_json};
use time::OffsetDateTime;

const ACKS: &str = "/v1/mailbox/acks";
const DAY: i64 = 86_400;
/// A page no test mailbox fills.
const ALL: Page = Page {
    items: 1000,
    bytes: usize::MAX,
};

/// Queues one message at the cell's time and returns its number.
async fn put(cell: &TestCell, mailbox_id: i64, bytes: &[u8]) -> Result<u64, StoreError> {
    let (kind, now) = (ItemKind::Message, cell.clock.unix());
    let store = &cell.state.store;
    store
        .enqueue(mailbox_id, kind, None, bytes.to_vec(), now)
        .await
}

/// Queues `n` messages and returns their numbers in the order given out.
async fn fill(cell: &TestCell, mailbox_id: i64, n: u8) -> Vec<u64> {
    let mut seqs = Vec::new();
    for byte in 0..n {
        seqs.push(put(cell, mailbox_id, &[byte]).await.unwrap());
    }
    seqs
}

/// The numbers the mailbox holds, lowest first.
async fn held(cell: &TestCell, mailbox_id: i64) -> Vec<u64> {
    let now = cell.clock.unix();
    let batch = cell.state.store.read_after(mailbox_id, 0, ALL, now).await;
    batch.unwrap().items.iter().map(|item| item.seq).collect()
}

/// A new account's device and its mailbox.
async fn device(cell: &TestCell) -> (TestClient, i64) {
    let client = TestClient::new_account(cell).await;
    let mailbox_id = client.mailbox_id(cell).await;
    (client, mailbox_id)
}

/// What one sweep says of the job called `name`.
async fn sweep(cell: &TestCell, name: &str) -> ApiResult<u64> {
    let results = sweeper::run_once(&cell.state).await;
    let found = results.into_iter().find(|(job, _)| *job == name);
    found.unwrap().1
}

#[tokio::test]
async fn sequence_numbers_start_at_one_and_have_no_gaps() {
    let cell = TestCell::start().await;
    let (_client, mailbox_id) = device(&cell).await;
    assert_eq!(fill(&cell, mailbox_id, 5).await, [1, 2, 3, 4, 5]);
    assert_eq!(held(&cell, mailbox_id).await, [1, 2, 3, 4, 5]);
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_enqueues_get_distinct_gapless_numbers() {
    let cell = TestCell::start().await;
    let (_client, mailbox_id) = device(&cell).await;
    let now = cell.clock.unix();
    let writers: Vec<_> = (0..50u8)
        .map(|byte| {
            let store = cell.state.store.clone();
            let kind = ItemKind::Message;
            tokio::spawn(
                async move { store.enqueue(mailbox_id, kind, None, vec![byte], now).await },
            )
        })
        .collect();
    let mut seqs = Vec::new();
    for writer in writers {
        seqs.push(writer.await.unwrap().unwrap());
    }
    seqs.sort_unstable();
    assert_eq!(seqs, (1..=50).collect::<Vec<u64>>());
    assert_eq!(held(&cell, mailbox_id).await, seqs);
}

#[tokio::test]
async fn sequences_are_per_mailbox() {
    let cell = TestCell::start().await;
    let (_first, one) = device(&cell).await;
    let (_second, two) = device(&cell).await;
    assert_eq!(fill(&cell, one, 3).await, [1, 2, 3]);
    assert_eq!(fill(&cell, two, 2).await, [1, 2]);
    assert_eq!(fill(&cell, one, 1).await, [4]);
}

#[tokio::test]
async fn numbers_are_not_reused_after_an_ack() {
    let cell = TestCell::start().await;
    let (_client, mailbox_id) = device(&cell).await;
    fill(&cell, mailbox_id, 3).await;
    assert_eq!(cell.state.store.ack(mailbox_id, 3).await.unwrap(), 3);
    assert!(held(&cell, mailbox_id).await.is_empty());
    assert_eq!(fill(&cell, mailbox_id, 1).await, [4]);
}

#[tokio::test]
async fn enqueue_to_an_unknown_mailbox_is_not_found() {
    let cell = TestCell::start().await;
    let (_client, mailbox_id) = device(&cell).await;
    let unknown = put(&cell, mailbox_id + 1, b"lost").await;
    assert!(matches!(unknown, Err(StoreError::NotFound)));
    // The refusal took no number from anyone.
    assert_eq!(fill(&cell, mailbox_id, 1).await, [1]);
}

#[tokio::test]
async fn read_after_returns_items_in_order_up_to_the_limit() {
    let cell = TestCell::start().await;
    let (_client, mailbox_id) = device(&cell).await;
    let group = Some("aaaaaaaaaaaaaaaaaaaaaaaaaa@cell.test".to_owned());
    let queued = [
        (ItemKind::Message, group.clone(), b"one".to_vec()),
        (ItemKind::Commit, group.clone(), b"two".to_vec()),
        (ItemKind::Welcome, group.clone(), b"three".to_vec()),
        (ItemKind::Request, None, b"four".to_vec()),
    ];
    let store = &cell.state.store;
    for (kind, group_id, bytes) in queued.clone() {
        let now = cell.clock.unix();
        let queue = store.enqueue(mailbox_id, kind, group_id, bytes, now);
        queue.await.unwrap();
    }

    let now = cell.clock.unix();
    let read = |after: u64, items: u32| async move {
        let page = Page { items, ..ALL };
        let batch = store.read_after(mailbox_id, after, page, now).await;
        let fields = |item: MailboxItem| (item.seq, (item.kind, item.group_id, item.ciphertext));
        batch
            .unwrap()
            .items
            .into_iter()
            .map(fields)
            .collect::<Vec<_>>()
    };
    let numbered = |seqs: std::ops::Range<usize>| -> Vec<_> {
        let pair = |index: usize| (index as u64 + 1, queued[index].clone());
        seqs.map(pair).collect()
    };
    assert_eq!(read(0, 10).await, numbered(0..4));
    assert_eq!(read(1, 2).await, numbered(1..3));
    assert!(read(4, 10).await.is_empty());
    // A number no mailbox reaches is above every item.
    assert!(read(u64::MAX, 10).await.is_empty());
}

#[tokio::test]
async fn a_read_stops_at_its_page_and_says_so() {
    let cell = TestCell::start().await;
    let (_client, mailbox_id) = device(&cell).await;
    for _ in 0..5 {
        put(&cell, mailbox_id, &[0u8; 400]).await.unwrap();
    }
    let (store, now) = (&cell.state.store, cell.clock.unix());
    let read = |after: u64, page: Page| async move {
        let batch = store
            .read_after(mailbox_id, after, page, now)
            .await
            .unwrap();
        let seqs: Vec<u64> = batch.items.iter().map(|item| item.seq).collect();
        (seqs, batch.more)
    };
    // By bytes: the item that fills the page is the last one taken.
    let kilobyte = Page { bytes: 1000, ..ALL };
    assert_eq!(read(0, kilobyte).await, (vec![1, 2, 3], true));
    assert_eq!(read(3, kilobyte).await, (vec![4, 5], false));
    // By count.
    assert_eq!(read(0, Page { items: 2, ..ALL }).await, (vec![1, 2], true));
    // One item is always taken, or a large one would never be read.
    assert_eq!(read(0, Page { bytes: 0, ..ALL }).await, (vec![1], true));
}

#[tokio::test]
async fn ack_deletes_through_the_number_and_keeps_the_rest() {
    let cell = TestCell::start().await;
    let (_client, mailbox_id) = device(&cell).await;
    let store = &cell.state.store;
    fill(&cell, mailbox_id, 5).await;
    assert_eq!(store.ack(mailbox_id, 3).await.unwrap(), 3);
    assert_eq!(held(&cell, mailbox_id).await, [4, 5]);
    assert_eq!(store.ack(mailbox_id, 3).await.unwrap(), 0);
    assert_eq!(store.ack(mailbox_id, u64::MAX).await.unwrap(), 2);
    assert!(held(&cell, mailbox_id).await.is_empty());
}

#[tokio::test]
async fn held_follows_the_head_and_the_counter() {
    let cell = TestCell::start().await;
    let (_client, mailbox_id) = device(&cell).await;
    let store = &cell.state.store;
    let held = |oldest, next| Held { oldest, next };
    assert_eq!(store.held(mailbox_id).await.unwrap(), held(None, 1));
    fill(&cell, mailbox_id, 3).await;
    assert_eq!(store.held(mailbox_id).await.unwrap(), held(Some(1), 4));
    store.ack(mailbox_id, 2).await.unwrap();
    assert_eq!(store.held(mailbox_id).await.unwrap(), held(Some(3), 4));
    // Emptied, the counter stays where it was.
    store.ack(mailbox_id, 3).await.unwrap();
    assert_eq!(store.held(mailbox_id).await.unwrap(), held(None, 4));
    let unknown = store.held(mailbox_id + 1).await;
    assert!(matches!(unknown, Err(StoreError::NotFound)));
}

#[tokio::test]
async fn ack_operation_answers_204_and_deletes() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device(&cell).await;
    fill(&cell, mailbox_id, 3).await;
    let body = json!({"through_seq": 2});
    let response = client.signed(&cell, Method::POST, ACKS, Some(body)).await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    assert!(response.body.is_empty());
    assert_eq!(held(&cell, mailbox_id).await, [3]);
}

#[tokio::test]
async fn ack_without_a_signature_is_401() {
    let cell = TestCell::start().await;
    let (_client, mailbox_id) = device(&cell).await;
    fill(&cell, mailbox_id, 2).await;
    let request = post_json(ACKS, &json!({"through_seq": 2}));
    assert_eq!(cell.send(request).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(held(&cell, mailbox_id).await, [1, 2]);
}

#[tokio::test]
async fn ack_only_touches_the_callers_mailbox() {
    let cell = TestCell::start().await;
    let (mine, my_mailbox) = device(&cell).await;
    let (_theirs, their_mailbox) = device(&cell).await;
    fill(&cell, my_mailbox, 2).await;
    fill(&cell, their_mailbox, 2).await;
    let body = json!({"through_seq": 2});
    let response = mine.signed(&cell, Method::POST, ACKS, Some(body)).await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    assert!(held(&cell, my_mailbox).await.is_empty());
    assert_eq!(held(&cell, their_mailbox).await, [1, 2]);
}

#[tokio::test]
async fn sweeper_removes_only_old_items() {
    let cell = TestCell::start().await;
    let (_client, mailbox_id) = device(&cell).await;
    fill(&cell, mailbox_id, 1).await;
    cell.advance(31 * DAY);
    fill(&cell, mailbox_id, 1).await;
    assert_eq!(sweep(&cell, "mailbox_items").await, Ok(1));
    assert_eq!(held(&cell, mailbox_id).await, [2]);
}

#[tokio::test]
async fn sweeper_keeps_everything_inside_the_window() {
    let cell = TestCell::start().await;
    let (_client, mailbox_id) = device(&cell).await;
    fill(&cell, mailbox_id, 2).await;
    // Thirty days to the second is still inside; one second more is not.
    cell.advance(30 * DAY);
    assert_eq!(sweep(&cell, "mailbox_items").await, Ok(0));
    assert_eq!(held(&cell, mailbox_id).await, [1, 2]);
    cell.advance(1);
    assert_eq!(sweep(&cell, "mailbox_items").await, Ok(2));
}

#[tokio::test]
async fn sweeper_removes_ended_challenges() {
    let cell = TestCell::start().await;
    TestClient::generate().nonce(&cell).await;
    cell.advance(299);
    assert_eq!(sweep(&cell, "challenges").await, Ok(0));
    cell.advance(2);
    assert_eq!(sweep(&cell, "challenges").await, Ok(1));
    assert_eq!(sweep(&cell, "challenges").await, Ok(0));
}

fn fails(_: AppState, _: OffsetDateTime) -> BoxFuture<'static, ApiResult<u64>> {
    Box::pin(async { Err(ApiError::Internal("a job that fails")) })
}

fn seven(_: AppState, _: OffsetDateTime) -> BoxFuture<'static, ApiResult<u64>> {
    Box::pin(async { Ok(7) })
}

#[tokio::test]
async fn a_failing_job_does_not_stop_the_next_one() {
    let cell = TestCell::start().await;
    let jobs: [(&str, Job); 2] = [("fails", fails), ("seven", seven)];
    let results = sweeper::run_jobs(&cell.state, &jobs).await;
    let failed = Err(ApiError::Internal("a job that fails"));
    assert_eq!(results, [("fails", failed), ("seven", Ok(7))]);
}

#[tokio::test]
async fn removing_a_device_deletes_its_items() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    let (kept, removed) = (
        first.mailbox_id(&cell).await,
        second.mailbox_id(&cell).await,
    );
    fill(&cell, kept, 2).await;
    fill(&cell, removed, 3).await;

    let path = format!("/v1/devices/{}", second.id());
    let response = first.signed(&cell, Method::DELETE, &path, None).await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    let store = &cell.state.store;
    assert_eq!(store.held(removed).await.unwrap().oldest, None);
    assert_eq!(held(&cell, kept).await, [1, 2]);
}
