//! The mailbox stream on a cell (docs/guidelines/delivery.md D4, D5, D7):
//! the lines it writes, when it says `ping` and `end`, what keeps it open
//! and what ends it. `resume.rs` has where it starts.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::task::Poll;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::api::delivery::mailbox::ItemKind;
use flare_server::auth::tokens::b64;
use flare_server::service;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use support::client::TestClient;
use support::stream::{
    LONG, MAILBOX, closes, device_with, ends, next_line, next_seqs, no_line_within, open,
    open_turns, queue, reader, stream,
};
use support::{START, TestCell};
use tokio::time::timeout;
use tokio_stream::StreamExt;

#[tokio::test]
async fn drain_then_end() {
    let cell = TestCell::start().await;
    let (client, _) = device_with(&cell, 3).await;
    let mut body = stream(&cell, &client, "?follow=false").await;
    assert_eq!(next_seqs(&mut body, 3).await, [1, 2, 3]);
    ends(&mut body).await;
}

#[tokio::test]
async fn empty_mailbox_without_follow_is_just_end() {
    let cell = TestCell::start().await;
    let (client, _) = device_with(&cell, 0).await;
    let mut body = stream(&cell, &client, "?follow=false").await;
    ends(&mut body).await;
}

#[tokio::test]
async fn item_line_carries_seq_kind_group_and_ciphertext() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 0).await;
    let group = "aaaaaaaaaaaaaaaaaaaaaaaaaa@cell.test";
    let bytes = [0xfb, 0xff, 0x00, 0x01];
    let queued = [
        (ItemKind::Commit, Some(group.to_owned())),
        (ItemKind::Request, None),
    ];
    for (kind, group_id) in queued {
        let queue =
            service::mailbox::enqueue(&cell.state, mailbox_id, kind, group_id, bytes.into());
        queue.await.unwrap();
    }

    let mut body = stream(&cell, &client, "?follow=false").await;
    let ciphertext = b64(&bytes);
    let commit = json!({"type": "item", "seq": 1, "kind": "commit",
        "group_id": group, "ciphertext": ciphertext});
    assert_eq!(next_line(&mut body).await, commit);
    let request = json!({"type": "item", "seq": 2, "kind": "request",
        "group_id": null, "ciphertext": ciphertext});
    assert_eq!(next_line(&mut body).await, request);
    ends(&mut body).await;
}

#[tokio::test]
async fn follow_receives_an_item_queued_after_the_stream_opened() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 0).await;
    let mut body = stream(&cell, &client, "?follow=true").await;
    no_line_within(&mut body, 100).await;
    for seq in 1..=3 {
        assert_eq!(queue(&cell, mailbox_id, b"late").await, seq);
        assert_eq!(next_seqs(&mut body, 1).await, [seq]);
    }
    no_line_within(&mut body, 50).await;
}

#[tokio::test]
async fn follow_is_the_default() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 1).await;
    let mut body = stream(&cell, &client, "").await;
    assert_eq!(next_seqs(&mut body, 1).await, [1]);
    // Drained, and neither `end` nor a closed body follows.
    no_line_within(&mut body, 100).await;
    queue(&cell, mailbox_id, b"late").await;
    assert_eq!(next_seqs(&mut body, 1).await, [2]);
}

#[tokio::test]
async fn more_than_a_page_arrives_in_order() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 250).await;
    let mut body = stream(&cell, &client, "?follow=false").await;
    assert_eq!(
        next_seqs(&mut body, 250).await,
        (1..=250).collect::<Vec<u64>>()
    );
    ends(&mut body).await;
    assert!(!cell.state.streams.is_open(&mailbox_id));
}

#[tokio::test]
async fn ping_arrives_on_an_idle_stream() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 0).await;
    let every = Duration::from_millis(50);
    let reader = reader(&client, mailbox_id);
    let lines = service::stream::open_with(cell.state.clone(), reader, None, true, every);
    let mut lines = lines.unwrap();
    for _ in 0..2 {
        let line = timeout(LONG, lines.next()).await.expect("a ping in time");
        assert_eq!(&line.unwrap().unwrap()[..], b"{\"type\":\"ping\"}\n");
    }
    // An item still comes through between pings.
    queue(&cell, mailbox_id, b"late").await;
    let line = timeout(LONG, lines.next()).await.expect("the item in time");
    let line: Value = serde_json::from_slice(&line.unwrap().unwrap()).unwrap();
    assert_eq!(line["seq"], 1);
}

/// When the cell last saw the device read its mailbox, as its list says.
async fn last_seen(cell: &TestCell, client: &TestClient) -> Value {
    let list = client.signed(cell, Method::GET, "/v1/devices", None).await;
    list.json()[0]["last_seen_at"].clone()
}

#[tokio::test]
async fn reading_sets_last_seen_at() {
    let cell = TestCell::start().await;
    let (client, _) = device_with(&cell, 0).await;
    assert_eq!(last_seen(&cell, &client).await, Value::Null);
    cell.advance(90);
    let mut body = stream(&cell, &client, "?follow=false").await;
    ends(&mut body).await;
    assert_eq!(last_seen(&cell, &client).await, "2026-01-01T00:01:30Z");
}

#[tokio::test]
async fn a_stream_that_stays_open_keeps_last_seen_fresh() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 0).await;
    let mut body = stream(&cell, &client, "").await;
    assert_eq!(last_seen(&cell, &client).await, "2026-01-01T00:00:00Z");
    // Written once an hour at most, on the stream's next turn.
    cell.advance(3599);
    queue(&cell, mailbox_id, b"early").await;
    assert_eq!(next_seqs(&mut body, 1).await, [1]);
    assert_eq!(last_seen(&cell, &client).await, "2026-01-01T00:00:00Z");
    cell.advance(1);
    queue(&cell, mailbox_id, b"later").await;
    assert_eq!(next_seqs(&mut body, 1).await, [2]);
    assert_eq!(last_seen(&cell, &client).await, "2026-01-01T01:00:00Z");
}

#[tokio::test]
async fn stream_headers_mark_unbuffered_ndjson() {
    let cell = TestCell::start().await;
    let (client, _) = device_with(&cell, 0).await;
    let response = open(&cell, &client, "?follow=false").await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    assert_eq!(headers[header::CONTENT_TYPE], "application/x-ndjson");
    assert_eq!(headers["x-accel-buffering"], "no");
}

#[tokio::test]
async fn stream_without_a_signature_is_401() {
    let cell = TestCell::start().await;
    let (_client, mailbox_id) = device_with(&cell, 1).await;
    let request = Request::get(MAILBOX).body(Body::empty()).unwrap();
    let response = cell.send(request).await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    assert_eq!(response.json()["detail"], "signature");
    assert!(!cell.state.streams.is_open(&mailbox_id));
}

#[tokio::test]
async fn a_followed_stream_is_open_and_a_drain_is_not() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 1).await;
    let open = |cell: &TestCell| cell.state.streams.is_open(&mailbox_id);
    assert!(!open(&cell));
    // A drain is told of nothing after it has read, so it is never "open":
    // an item that lands behind it has to wake the device another way.
    let mut drain = stream(&cell, &client, "?follow=false").await;
    assert_eq!(next_seqs(&mut drain, 1).await, [1]);
    assert!(!open(&cell));
    ends(&mut drain).await;

    // A followed stream is open from its first line to its last, also
    // between the turns in which it reads.
    let mut body = stream(&cell, &client, "").await;
    assert_eq!(next_seqs(&mut body, 1).await, [1]);
    for seq in 2..=4 {
        assert!(open(&cell));
        queue(&cell, mailbox_id, b"late").await;
        assert!(open(&cell));
        assert_eq!(next_seqs(&mut body, 1).await, [seq]);
    }
    drop(body);
    assert!(open_turns(&cell, mailbox_id, false).await);
}

#[tokio::test]
async fn a_third_drain_ends_the_oldest() {
    let cell = TestCell::start().await;
    let (client, _) = device_with(&cell, 40).await;
    // Nobody reads the first: its task waits on a full buffer.
    let mut first = stream(&cell, &client, "?follow=false").await;
    let _second = stream(&cell, &client, "?follow=false").await;
    let _third = stream(&cell, &client, "?follow=false").await;
    // Its body gives at most the lines already waiting, then closes with
    // no `end`: not all 40.
    let mut items = 0;
    while let Some(frame) = timeout(LONG, first.frame()).await.expect("it closes") {
        let text = String::from_utf8(frame.unwrap().into_data().unwrap().to_vec()).unwrap();
        assert!(!text.contains("\"end\""), "{text}");
        items += text.matches("\"item\"").count();
    }
    assert!(items <= service::stream::BUFFERED + 1, "{items}");
}

#[tokio::test]
async fn a_stop_ends_followed_streams_without_a_line() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 0).await;
    let mut body = stream(&cell, &client, "").await;
    no_line_within(&mut body, 50).await;
    cell.state.closing.begin();
    closes(&mut body).await;
    assert!(open_turns(&cell, mailbox_id, false).await);

    // A reader that arrives while the cell is stopping is sent away at
    // once, the same way.
    queue(&cell, mailbox_id, b"late").await;
    let mut late = stream(&cell, &client, "").await;
    closes(&mut late).await;
}

#[tokio::test]
async fn removing_the_device_ends_its_open_stream() {
    let cell = TestCell::start().await;
    let first = TestClient::new_account(&cell).await;
    let second = first.add_device(&cell).await;
    let mailbox_id = second.mailbox_id(&cell).await;
    let mut body = stream(&cell, &second, "").await;
    no_line_within(&mut body, 100).await;
    assert!(cell.state.streams.is_open(&mailbox_id));

    let path = format!("/v1/devices/{}", second.id());
    let removed = first.signed(&cell, Method::DELETE, &path, None).await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    closes(&mut body).await;
    assert!(open_turns(&cell, mailbox_id, false).await);

    // What senders still queue for it reaches nobody.
    queue(&cell, mailbox_id, b"late").await;
    let again = open(&cell, &second, "").await;
    assert_eq!(again.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn an_ended_credential_ends_its_open_stream() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let agent = sponsor.store_agent(&cell, Some(START + 100)).await;
    let mailbox_id = agent.mailbox_id(&cell).await;
    let mut body = stream(&cell, &agent, "").await;
    queue(&cell, mailbox_id, b"in time").await;
    assert_eq!(next_seqs(&mut body, 1).await, [1]);

    // From the second its credential ends, the stream it opened before
    // delivers nothing more: the next item closes it instead.
    cell.advance(100);
    queue(&cell, mailbox_id, b"too late").await;
    closes(&mut body).await;
    assert!(open_turns(&cell, mailbox_id, false).await);
}

#[tokio::test]
async fn a_send_whose_request_is_dropped_still_wakes_the_stream() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 0).await;
    let mut body = stream(&cell, &client, "").await;
    no_line_within(&mut body, 50).await;

    // A sender that hangs up: its request is polled once, which starts the
    // write, and is then dropped, as a handler is when its client goes.
    let (kind, bytes) = (ItemKind::Message, b"sent".to_vec());
    let send = service::mailbox::enqueue(&cell.state, mailbox_id, kind, None, bytes);
    let mut send = Box::pin(send);
    let first = std::future::poll_fn(|cx| Poll::Ready(send.as_mut().poll(cx))).await;
    assert!(first.is_pending());
    drop(send);
    // The item is queued either way; what must not be lost is the wake.
    assert_eq!(next_seqs(&mut body, 1).await, [1]);
}
