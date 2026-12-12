//! The log's pages and the monitor that reads them (docs/guidelines/keys.md
//! K5, K6; ARCHITECTURE.md §7): pages stop at the settled head, carry the
//! frontier of their start and are charged by what they hold, a token
//! before any read; the monitor keeps what it read only once a page reaches
//! the head and its root checks, and refuses a stale head.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::{StatusCode, header};
use flare_server::keylog::leaf::{Kind, Leaf};
use flare_server::keylog::log::SETTLE_SECS;
use flare_server::keylog::tree::{self, Hash};
use flare_server::ratelimit::Class;
use flare_server::state::Clock;
use serde_json::Value;
use support::client::TestClient;
use support::keylog::{append, bytes, directory_key, fold, from_wire, frontier_of, get};
use support::monitor::Monitor;
use support::{START, TestCell};
use time::OffsetDateTime;

/// The hashes of a page's leaves, over their wire bytes.
fn hashes_of(page: &Value) -> Vec<Hash> {
    let wires = page["leaves"].as_array().unwrap().iter();
    wires
        .map(|wire| from_wire(&bytes(wire)).unwrap().hash())
        .collect()
}

fn served_frontier(page: &Value) -> Vec<Hash> {
    page["frontier"]
        .as_array()
        .unwrap()
        .iter()
        .map(bytes)
        .collect()
}

/// A cell whose log is the key leaf, an account, a binding at slot
/// `[9; 32]` nobody made, and two more accounts, settled.
async fn five_leaves() -> TestCell {
    let cell = TestCell::start().await;
    append(&cell, Leaf::account([1; 32], [1; 32], [1; 32])).await;
    append(&cell, Leaf::binding([9; 32], [0x66; 32], [0x77; 32])).await;
    append(&cell, Leaf::account([3; 32], [3; 32], [3; 32])).await;
    append(&cell, Leaf::account([4; 32], [4; 32], [4; 32])).await;
    cell.advance(SETTLE_SECS);
    cell
}

#[tokio::test]
async fn leaves_come_in_pages_up_to_the_head() {
    let cell = TestCell::start().await;
    for _ in 0..5 {
        TestClient::new_account(&cell).await;
    }
    cell.advance(SETTLE_SECS);
    let page = |query: String| {
        let cell = &cell;
        async move {
            get(cell, &format!("/v1/key-log/leaves?{query}"))
                .await
                .json()
        }
    };
    let all = page("start=0".to_owned()).await;
    let hashes = hashes_of(&all);
    assert_eq!(hashes.len(), 6);
    assert_eq!(all["head"]["size"], 6);
    let root: Hash = bytes(&all["head"]["root"]);
    assert_eq!(root, tree::root(&hashes));
    assert!(served_frontier(&all).is_empty());
    // One set bit, two, and two again: each frontier is the roots of the
    // complete subtrees before `start`, and the page folds into it to the
    // head's root.
    for start in [2usize, 3, 5] {
        let from = page(format!("start={start}")).await;
        let frontier = served_frontier(&from);
        assert_eq!(frontier, frontier_of(&hashes, start), "start={start}");
        let leaves = hashes_of(&from);
        assert_eq!(leaves, hashes[start..], "start={start}");
        assert_eq!(fold(start as u64, frontier, &leaves), root, "start={start}");
    }
    assert_eq!(
        frontier_of(&hashes, 3),
        [tree::root(&hashes[..2]), hashes[2]]
    );
    assert_eq!(
        frontier_of(&hashes, 5),
        [tree::root(&hashes[..4]), hashes[4]]
    );
    let empty = page("start=6".to_owned()).await;
    assert_eq!(empty["leaves"].as_array().unwrap().len(), 0);
    for (query, code) in [
        ("start=7", "start_beyond_log"),
        ("start=0&count=0", "page_size"),
        ("start=0&count=1025", "page_size"),
    ] {
        let refused = get(&cell, &format!("/v1/key-log/leaves?{query}")).await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
        assert_eq!(refused.json()["code"], code, "{query}");
    }
    // A leaf appended less than ten seconds ago is in no page.
    TestClient::new_account(&cell).await;
    cell.advance(SETTLE_SECS - 1);
    let unsettled = page("start=6".to_owned()).await;
    assert_eq!(
        (
            unsettled["leaves"].as_array().unwrap().len(),
            &unsettled["head"]["size"]
        ),
        (0, &6.into())
    );
}

#[tokio::test]
async fn pages_are_charged_by_leaves_returned() {
    let cell = TestCell::start_limited().await;
    for i in 1..128u8 {
        append(&cell, Leaf::account([i; 32], [i; 32], [i; 32])).await;
    }
    cell.advance(SETTLE_SECS);
    for _ in 0..300 {
        let page = get(&cell, "/v1/key-log/leaves?start=0&count=128").await;
        assert_eq!(page.status, StatusCode::OK);
        assert_eq!(page.json()["leaves"].as_array().unwrap().len(), 128);
    }
    let refused = get(&cell, "/v1/key-log/leaves?start=0&count=1").await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused.json()["code"], "rate_limited");
    assert_eq!(refused.headers[header::RETRY_AFTER], "1");
    // Charged before any read: a `start` past the head is refused for the
    // bucket, not read and answered 422.
    let past = get(&cell, "/v1/key-log/leaves?start=100000").await;
    assert_eq!(past.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_refused_page_keeps_the_verified_size_and_the_retry_finds_what_it_held() {
    let mut cell = five_leaves().await;
    let mut monitor = Monitor::start(&cell, directory_key(&cell).await).await;
    monitor.page = 3;
    // One page's token: the second page is refused.
    cell.limit(Class::KeyLogLeaves, 1, 0);
    assert_eq!(monitor.catch_up(&cell).await, Err("page refused"));
    assert_eq!((monitor.size, monitor.frontier.len()), (0, 0));
    cell.limit(Class::KeyLogLeaves, 100_000, 36_000);
    let found = monitor.catch_up(&cell).await.unwrap();
    assert_eq!(monitor.size, 5);
    let report = Monitor::report(&found, ([9; 32], 0), ([0; 32], [0; 32]), &[]);
    assert_eq!(report.foreign, vec![2]);
}

#[tokio::test]
async fn a_page_whose_leaves_miss_the_root_is_refused_and_kept_nowhere() {
    let cell = five_leaves().await;
    let mut monitor = Monitor::start(&cell, directory_key(&cell).await).await;
    let conn = rusqlite::Connection::open(&cell.state.config.db).unwrap();
    conn.execute(
        "UPDATE log_leaves SET commitment = ?1 WHERE idx = 3",
        [[0x55u8; 32]],
    )
    .unwrap();
    assert_eq!(monitor.catch_up(&cell).await, Err("root"));
    assert_eq!((monitor.size, monitor.frontier.len()), (0, 0));
}

#[tokio::test]
async fn a_head_older_than_an_hour_by_the_devices_clock_is_refused() {
    let mut cell = five_leaves().await;
    let mut monitor = Monitor::start(&cell, directory_key(&cell).await).await;
    // The device's clock two hours ahead of the cell's.
    let ahead = OffsetDateTime::from_unix_timestamp(START + SETTLE_SECS + 7200).unwrap();
    cell.clock = Clock::fixed(ahead);
    assert_eq!(monitor.catch_up(&cell).await, Err("stale head"));
    assert_eq!(monitor.size, 0);
}

#[tokio::test]
async fn the_monitor_reads_a_full_log_in_pages() {
    let cell = five_leaves().await;
    let mut monitor = Monitor::start(&cell, directory_key(&cell).await).await;
    monitor.page = 2;
    let found = monitor.catch_up(&cell).await.unwrap();
    let kinds: Vec<Kind> = found
        .iter()
        .map(|(_, _, leaf)| leaf.as_ref().unwrap().kind)
        .collect();
    assert_eq!(
        kinds,
        [
            Kind::Key,
            Kind::Account,
            Kind::Binding,
            Kind::Account,
            Kind::Account
        ]
    );
    assert_eq!(monitor.size, 5);
}
