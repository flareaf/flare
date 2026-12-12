//! The wake window (docs/guidelines/push.md P1 to P4): one wake per device
//! per window, and an arrival inside it woken once at its end, never later
//! than a window from now, unless the mailbox was drained, a stream opened
//! or the server began to stop meanwhile. Real seconds with
//! `set_window(1)`: the stub is reached over sockets, so no paused clock.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use flare_server::api::delivery::mailbox::ItemKind;
use flare_server::push::Wake;
use support::TestCell;
use support::client::TestClient;
use support::push_stub::{self, PushStub, registered, wake};
use support::stream;

/// A cell on the stub, and a device registered at the stub's `/up/<name>`
/// with one item waiting, queued without `arrived`.
async fn waiting(stub: &PushStub, name: &str) -> (TestCell, TestClient, i64, u64) {
    let cell = push_stub::start_with_push(stub, true).await;
    let client = TestClient::new_account(&cell).await;
    registered(&cell, &client, "unifiedpush", &stub.up(name)).await;
    let mailbox_id = client.mailbox_id(&cell).await;
    let now = cell.clock.unix();
    let queued = cell
        .state
        .store
        .enqueue(mailbox_id, ItemKind::Message, None, b"x".to_vec(), now);
    let seq = queued.await.unwrap();
    (cell, client, mailbox_id, seq)
}

/// Waits up to five seconds for the deferred wake of `mailbox_id` to have
/// decided, and a moment more for a send it would make.
async fn settled(cell: &TestCell, mailbox_id: i64) {
    for _ in 0..500 {
        if !cell.state.push.is_deferred(mailbox_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!cell.state.push.is_deferred(mailbox_id));
    tokio::time::sleep(Duration::from_millis(200)).await;
}

#[tokio::test]
async fn arrival_inside_the_window_sends_nothing_at_once() {
    let stub = PushStub::start().await;
    let (cell, _, mailbox_id, _) = waiting(&stub, "now").await;
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Sent);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Deferred);
    assert_eq!(stub.seen("/up/now").len(), 1);
}

#[tokio::test]
async fn debounced_arrival_is_woken_when_the_window_ends() {
    let stub = PushStub::start().await;
    let (cell, _, mailbox_id, _) = waiting(&stub, "later").await;
    cell.state.push.set_window(1);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Sent);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Deferred);
    assert_eq!(stub.seen("/up/later").len(), 1);
    let seen = stub.wait_for("/up/later", 2).await;
    assert_eq!(seen.len(), 2);
    assert_eq!(&seen[1].body[..], b"wake");
}

#[tokio::test]
async fn a_deferred_wake_waits_no_longer_than_the_window() {
    let stub = PushStub::start().await;
    let (cell, _, mailbox_id, _) = waiting(&stub, "stepped").await;
    cell.state.push.set_window(1);
    // The clock stepped back an hour since the last wake.
    let ahead = cell.clock.unix() + 3600;
    let claimed = cell.state.store.push_claim_wake(mailbox_id, ahead, 1);
    claimed.await.unwrap();
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Deferred);
    assert_eq!(stub.wait_for("/up/stepped", 1).await.len(), 1);
}

#[tokio::test]
async fn deferred_wake_is_skipped_when_the_mailbox_was_drained() {
    let stub = PushStub::start().await;
    let (cell, _, mailbox_id, seq) = waiting(&stub, "acked").await;
    cell.state.push.set_window(1);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Sent);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Deferred);
    cell.state.store.ack(mailbox_id, seq).await.unwrap();
    settled(&cell, mailbox_id).await;
    assert_eq!(stub.seen("/up/acked").len(), 1);

    // The same with a stream opened instead.
    let (cell, client, mailbox_id, _) = waiting(&stub, "streamed").await;
    cell.state.push.set_window(1);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Sent);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Deferred);
    let _body = stream::stream(&cell, &client, "").await;
    assert!(stream::open_turns(&cell, mailbox_id, true).await);
    settled(&cell, mailbox_id).await;
    assert_eq!(stub.seen("/up/streamed").len(), 1);
}

#[tokio::test]
async fn a_server_stopping_sends_no_deferred_wake() {
    let stub = PushStub::start().await;
    let (cell, _, mailbox_id, _) = waiting(&stub, "stopped").await;
    cell.state.push.set_window(1);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Sent);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Deferred);
    cell.state.closing.begin();
    // Past the window's end, when it would have been sent.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    settled(&cell, mailbox_id).await;
    assert_eq!(stub.seen("/up/stopped").len(), 1);
}

#[tokio::test]
async fn two_debounced_arrivals_schedule_one_deferred_wake() {
    let stub = PushStub::start().await;
    let (cell, _, mailbox_id, _) = waiting(&stub, "twice").await;
    cell.state.push.set_window(1);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Sent);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Deferred);
    assert_eq!(wake(&cell, mailbox_id).await, Wake::Deferred);
    assert_eq!(stub.wait_for("/up/twice", 2).await.len(), 2);
    settled(&cell, mailbox_id).await;
    assert_eq!(stub.seen("/up/twice").len(), 2);
}
