//! Bounds on a mailbox's streams (docs/guidelines/delivery.md D18): four
//! followed streams, the newest taking the oldest's place, six bodies alive
//! at most, and a reader that takes nothing let go.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use flare_server::api::delivery::mailbox::ItemKind;
use flare_server::service;
use flare_server::service::stream::{
    BUFFERED, Lines, MAX_BODIES, PING_EVERY, SEND_WITHIN, open_with,
};
use serde_json::Value;
use support::TestCell;
use support::client::TestClient;
use support::stream::{
    LONG, closes, device_with, ends, next_seqs, open, open_turns, queue, reader, stream,
};
use tokio::time::timeout;
use tokio_stream::StreamExt;

/// More items than a stream buffers: the rest wait for the reader.
const OVER: u8 = 20;
const _: () = assert!(OVER as usize == BUFFERED + 4);

/// `n` followed streams of `client`'s mailbox, in the order they opened.
async fn followed(cell: &TestCell, client: &TestClient, n: usize) -> Vec<Body> {
    let mut bodies = Vec::with_capacity(n);
    for _ in 0..n {
        bodies.push(stream(cell, client, "").await);
    }
    bodies
}

/// A followed stream nobody reads. It must be kept: dropped, its next line
/// fails at once and no limit is ever reached.
fn unread(cell: &TestCell, client: &TestClient, mailbox_id: i64) -> Lines {
    let reader = reader(client, mailbox_id);
    open_with(cell.state.clone(), reader, None, true, PING_EVERY).unwrap()
}

/// The number of the stream's next line, or `None` when it has ended.
async fn seq_of(lines: &mut Lines) -> Option<u64> {
    let next = timeout(LONG, lines.next()).await;
    let line = next.expect("a line or the end in time")?;
    let line: Value = serde_json::from_slice(&line.unwrap()).unwrap();
    assert_eq!(line["type"], "item", "{line}");
    line["seq"].as_u64()
}

/// The numbers `lines` gives before it ends.
async fn rest_of(lines: &mut Lines) -> Vec<u64> {
    let mut seqs = Vec::new();
    while let Some(seq) = seq_of(lines).await {
        seqs.push(seq);
    }
    seqs
}

fn through(last: usize) -> Vec<u64> {
    (1..=last).map(|seq| seq as u64).collect()
}

#[tokio::test]
async fn a_fifth_followed_stream_ends_the_oldest() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 0).await;
    let mut bodies = followed(&cell, &client, 5).await;
    // No `end` line and no other: the body closes, as at a stop.
    let mut oldest = bodies.remove(0);
    closes(&mut oldest).await;
    assert!(cell.state.streams.is_open(&mailbox_id));

    queue(&cell, mailbox_id, b"one").await;
    for body in &mut bodies {
        assert_eq!(next_seqs(body, 1).await, [1]);
    }
    // The displaced stream gave its place back: with the four gone, none
    // is held.
    drop(bodies);
    assert!(open_turns(&cell, mailbox_id, false).await);
}

#[tokio::test]
async fn the_oldest_goes_each_time_another_opens() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 0).await;
    let mut bodies = followed(&cell, &client, 5).await;
    closes(&mut bodies[0]).await;
    queue(&cell, mailbox_id, b"one").await;
    for body in &mut bodies[1..] {
        assert_eq!(next_seqs(body, 1).await, [1]);
    }

    let mut sixth = stream(&cell, &client, "").await;
    closes(&mut bodies[1]).await;
    queue(&cell, mailbox_id, b"two").await;
    for body in &mut bodies[2..] {
        assert_eq!(next_seqs(body, 1).await, [2]);
    }
    assert_eq!(next_seqs(&mut sixth, 2).await, [1, 2]);
}

#[tokio::test]
async fn a_drain_takes_no_place_and_is_not_ended() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 1).await;
    let mut bodies = followed(&cell, &client, 4).await;
    for body in &mut bodies {
        assert_eq!(next_seqs(body, 1).await, [1]);
    }
    for _ in 0..3 {
        let mut drain = stream(&cell, &client, "?follow=false").await;
        assert_eq!(next_seqs(&mut drain, 1).await, [1]);
        ends(&mut drain).await;
    }
    // No drain took a place: all four followed streams are still told.
    queue(&cell, mailbox_id, b"two").await;
    for body in &mut bodies {
        assert_eq!(next_seqs(body, 1).await, [2]);
    }

    // And a drain is not what a fifth followed stream ends.
    let mut drain = stream(&cell, &client, "?follow=false").await;
    let _fifth = stream(&cell, &client, "").await;
    closes(&mut bodies[0]).await;
    assert_eq!(next_seqs(&mut drain, 2).await, [1, 2]);
    ends(&mut drain).await;
}

#[tokio::test]
async fn another_mailboxes_streams_are_untouched() {
    let cell = TestCell::start().await;
    let (first, first_mailbox) = device_with(&cell, 0).await;
    let (second, _) = device_with(&cell, 0).await;
    let mut ours = followed(&cell, &first, 4).await;
    let mut theirs = followed(&cell, &second, 5).await;
    closes(&mut theirs[0]).await;
    queue(&cell, first_mailbox, b"one").await;
    for body in &mut ours {
        assert_eq!(next_seqs(body, 1).await, [1]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_displaced_stream_ends_while_its_reader_takes_nothing() {
    let cell = TestCell::start().await;
    let began = tokio::time::Instant::now();
    let (client, mailbox_id) = device_with(&cell, OVER).await;
    let mut stalled = unread(&cell, &client, mailbox_id);
    // A second on: its buffer is full and it waits for room for the next
    // line. Time is the test's.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let newer: Vec<_> = (0..4).map(|_| unread(&cell, &client, mailbox_id)).collect();
    drop(newer);
    // The fourth took its place, and it gave the place up without waiting
    // for its reader.
    assert!(open_turns(&cell, mailbox_id, false).await);
    assert!(began.elapsed() < SEND_WITHIN);
    assert_eq!(rest_of(&mut stalled).await, through(BUFFERED));
}

#[tokio::test(start_paused = true)]
async fn a_reader_that_takes_nothing_for_a_minute_is_let_go() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, OVER).await;
    let mut stalled = unread(&cell, &client, mailbox_id);
    // Half a second short of the minute it is still held; `open_turns`
    // then looks for a second, which the minute ends in.
    tokio::time::sleep(SEND_WITHIN - Duration::from_millis(500)).await;
    assert!(cell.state.streams.is_open(&mailbox_id));
    assert!(open_turns(&cell, mailbox_id, false).await);
    // What waited is still the reader's, and then the body ends with no
    // `end` line.
    assert_eq!(rest_of(&mut stalled).await, through(BUFFERED));

    // Nothing was deleted, so the reader that connects again misses
    // nothing.
    let held = cell.state.store.held(mailbox_id).await.unwrap();
    assert_eq!((held.oldest, held.next), (Some(1), u64::from(OVER) + 1));
    let mut drain = stream(&cell, &client, "?since_seq=16&follow=false").await;
    assert_eq!(next_seqs(&mut drain, 4).await, [17, 18, 19, 20]);
    ends(&mut drain).await;
}

#[tokio::test(start_paused = true)]
async fn a_slow_reader_that_keeps_taking_lines_is_kept() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, OVER).await;
    let mut slow = unread(&cell, &client, mailbox_id);
    let mut taken = Vec::new();
    // The minute is each line's own: one line taken every 59 seconds keeps
    // the stream.
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_secs(59)).await;
        taken.push(seq_of(&mut slow).await.unwrap());
        assert!(cell.state.streams.is_open(&mailbox_id));
    }
    while taken.len() < usize::from(OVER) {
        taken.push(seq_of(&mut slow).await.unwrap());
    }
    assert_eq!(taken, through(usize::from(OVER)));
}

#[tokio::test]
async fn a_mailbox_has_six_bodies_alive_at_most() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 0).await;
    // The fifth and sixth end the oldest streams, whose bodies are still
    // held, as a connection that takes a little at a time holds them.
    let mut held: Vec<Lines> = (0..MAX_BODIES)
        .map(|_| unread(&cell, &client, mailbox_id))
        .collect();
    let reader = || reader(&client, mailbox_id);
    let seventh = open_with(cell.state.clone(), reader(), None, true, PING_EVERY);
    assert!(seventh.is_err());
    let refused = open(&cell, &client, "").await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    // A body that ends gives its place back, as one the connection drops.
    assert_eq!(rest_of(&mut held[0]).await, Vec::<u64>::new());
    drop(held.pop());
    for _ in 0..2 {
        held.push(open_with(cell.state.clone(), reader(), None, true, PING_EVERY).unwrap());
    }
    assert!(open_with(cell.state.clone(), reader(), None, true, PING_EVERY).is_err());
}

#[tokio::test]
async fn a_line_larger_than_the_buffer_still_goes() {
    let settings = [("FLARE_MAX_HANDSHAKE_BYTES", (3 << 20).to_string())];
    let cell = TestCell::start_with_settings("cell.test", &settings).await;
    let (client, mailbox_id) = device_with(&cell, 0).await;
    for _ in 0..2 {
        let (kind, bytes) = (ItemKind::Commit, vec![7u8; 3 << 20]);
        let queued = service::mailbox::enqueue(&cell.state, mailbox_id, kind, None, bytes);
        queued.await.unwrap();
    }
    let mut body = stream(&cell, &client, "?follow=false").await;
    assert_eq!(next_seqs(&mut body, 2).await, [1, 2]);
    ends(&mut body).await;
}
