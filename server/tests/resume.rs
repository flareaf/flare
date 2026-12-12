//! Where a mailbox stream starts (docs/guidelines/delivery.md D6): after
//! `since_seq` when that is a place in the mailbox, and from the oldest item
//! held, behind a `reset`, when it is not: items the reader never had were
//! deleted, or the mailbox has not reached that number.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use flare_server::store::mailbox::Held;
use flare_server::sweeper;
use support::TestCell;
use support::stream::{device_with, ends, next_seqs, queue, resets, stream};

const DAY: i64 = 86_400;

#[tokio::test]
async fn resume_after_since_seq() {
    let cell = TestCell::start().await;
    let (client, _) = device_with(&cell, 5).await;
    let mut body = stream(&cell, &client, "?since_seq=2&follow=false").await;
    assert_eq!(next_seqs(&mut body, 3).await, [3, 4, 5]);
    ends(&mut body).await;
}

#[tokio::test]
async fn stale_since_seq_gets_reset_then_the_oldest() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 5).await;
    cell.state.store.ack(mailbox_id, 3).await.unwrap();
    for stale in [0, 1, 2] {
        let query = format!("?since_seq={stale}&follow=false");
        let mut body = stream(&cell, &client, &query).await;
        resets(&mut body).await;
        assert_eq!(next_seqs(&mut body, 2).await, [4, 5]);
        ends(&mut body).await;
    }
}

#[tokio::test]
async fn since_seq_just_before_the_oldest_gets_no_reset() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 5).await;
    cell.state.store.ack(mailbox_id, 3).await.unwrap();
    // The reader that has 3 missed nothing, and neither did one that names
    // no place at all.
    for query in ["?since_seq=3&follow=false", "?follow=false"] {
        let mut body = stream(&cell, &client, query).await;
        assert_eq!(next_seqs(&mut body, 2).await, [4, 5]);
        ends(&mut body).await;
    }
}

#[tokio::test]
async fn a_place_the_mailbox_has_not_reached_gets_reset_and_misses_nothing() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 3).await;
    // A mailbox restored from its copy counts from where the copy stopped,
    // while its device may hold a number from after it. The next number
    // here is 4: a reader "at 4" or beyond has a place that does not exist.
    for ahead in [4, 10, u64::MAX] {
        let query = format!("?since_seq={ahead}&follow=false");
        let mut body = stream(&cell, &client, &query).await;
        resets(&mut body).await;
        assert_eq!(next_seqs(&mut body, 3).await, [1, 2, 3]);
        ends(&mut body).await;
    }
    // Followed, it also gets what is queued next, under numbers at or
    // below the one it named.
    let mut body = stream(&cell, &client, "?since_seq=10").await;
    resets(&mut body).await;
    assert_eq!(next_seqs(&mut body, 3).await, [1, 2, 3]);
    assert_eq!(queue(&cell, mailbox_id, b"next").await, 4);
    assert_eq!(next_seqs(&mut body, 1).await, [4]);
}

#[tokio::test]
async fn an_emptied_mailbox_resets_a_reader_that_missed_items() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 5).await;
    let store = &cell.state.store;
    // The device stored 1 and 2. Nobody collected 3 to 5 in time, and the
    // sweep took them (D3): the mailbox holds nothing and stands at 6.
    store.ack(mailbox_id, 2).await.unwrap();
    cell.advance(31 * DAY);
    sweeper::run_once(&cell.state).await;
    let held = store.held(mailbox_id).await.unwrap();
    assert_eq!(
        held,
        Held {
            oldest: None,
            next: 6
        }
    );

    let mut body = stream(&cell, &client, "?since_seq=2&follow=false").await;
    resets(&mut body).await;
    ends(&mut body).await;
    // A reader that had all five missed nothing, and what comes next
    // carries on from its place.
    let mut body = stream(&cell, &client, "?since_seq=5&follow=false").await;
    ends(&mut body).await;
    assert_eq!(queue(&cell, mailbox_id, b"next").await, 6);
    let mut body = stream(&cell, &client, "?since_seq=5&follow=false").await;
    assert_eq!(next_seqs(&mut body, 1).await, [6]);
    ends(&mut body).await;
}

#[tokio::test]
async fn a_new_mailbox_gets_no_reset() {
    let cell = TestCell::start().await;
    let (client, _) = device_with(&cell, 0).await;
    for query in ["?since_seq=0&follow=false", "?follow=false"] {
        let mut body = stream(&cell, &client, query).await;
        ends(&mut body).await;
    }
}
