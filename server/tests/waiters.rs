//! Waiters (docs/guidelines/delivery.md D5, D18): a place on a key is held
//! until it is dropped, a wake-up taken before a notify is not missed, a
//! notify reaches its own key only, a place taken within a limit displaces
//! the oldest, and `Prefer: wait=N` is read with a cap.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue};
use flare_server::waiters::{Parked, Waiters, prefer_wait};
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// Longer than any test takes: a wait that reaches it has failed.
const LONG: Duration = Duration::from_secs(5);
const SHORT: Duration = Duration::from_millis(20);

/// A task that takes a place on `key` and waits for its next wake-up; true
/// when it was woken. These tests run on one thread, so giving way once
/// lets the new task run up to its wait.
async fn park(waiters: &Waiters<&'static str>, key: &'static str) -> JoinHandle<bool> {
    let table = waiters.clone();
    let handle = tokio::spawn(async move {
        let parked = table.park(key);
        timeout(LONG, parked.woken()).await.is_ok()
    });
    tokio::task::yield_now().await;
    assert!(waiters.is_open(&key));
    handle
}

/// Whether a newer place has taken this one's.
async fn is_displaced(parked: &Parked<&'static str>) -> bool {
    timeout(SHORT, parked.displaced()).await.is_ok()
}

fn prefer(value: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("prefer", HeaderValue::from_static(value));
    headers
}

#[tokio::test]
async fn notify_wakes_a_parked_waiter() {
    let waiters = Waiters::new();
    let parked = park(&waiters, "key").await;
    waiters.notify(&"key");
    assert!(parked.await.unwrap());
}

#[tokio::test]
async fn a_wake_up_taken_before_the_notify_is_not_missed() {
    let waiters = Waiters::new();
    let parked = waiters.park("key");
    // Taken, not yet awaited: this is the stream between arming and
    // reading. The notify that lands now must still wake it.
    let woken = parked.woken();
    waiters.notify(&"key");
    assert!(timeout(SHORT, woken).await.is_ok());
}

#[tokio::test]
async fn a_notify_before_the_wake_up_is_taken_is_not_remembered() {
    let waiters = Waiters::new();
    waiters.notify(&"key");
    let parked = waiters.park("key");
    waiters.notify(&"key");
    assert!(timeout(SHORT, parked.woken()).await.is_err());
}

#[tokio::test]
async fn a_key_is_open_while_a_place_is_held() {
    let waiters = Waiters::new();
    assert!(!waiters.is_open(&"key"));
    let first = waiters.park("key");
    let second = waiters.park("key");
    assert!(waiters.is_open(&"key"));
    drop(first);
    assert!(waiters.is_open(&"key"));
    drop(second);
    assert!(!waiters.is_open(&"key"));
}

#[tokio::test]
async fn notify_wakes_every_waiter_on_the_key_and_no_other_key() {
    let waiters = Waiters::new();
    let first = park(&waiters, "woken").await;
    let second = park(&waiters, "woken").await;
    let mut other = park(&waiters, "left").await;
    waiters.notify(&"woken");
    assert!(first.await.unwrap());
    assert!(second.await.unwrap());
    assert!(!waiters.is_open(&"woken"));

    // The other key's task is still parked, and its own notify ends it.
    let still_parked = timeout(SHORT, &mut other).await;
    assert!(still_parked.is_err());
    assert!(waiters.is_open(&"left"));
    waiters.notify(&"left");
    assert!(other.await.unwrap());
}

#[tokio::test]
async fn a_dropped_wait_gives_its_place_back() {
    let waiters = Waiters::new();
    let first = park(&waiters, "key").await;
    let second = park(&waiters, "key").await;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    // One place given back; the key is open while the other task is parked.
    assert!(waiters.is_open(&"key"));
    second.abort();
    assert!(second.await.unwrap_err().is_cancelled());
    assert!(!waiters.is_open(&"key"));
}

#[tokio::test]
async fn a_place_over_the_limit_displaces_the_oldest_and_only_it() {
    let waiters = Waiters::new();
    let places: Vec<_> = (0..4).map(|_| waiters.park_within("key", 4)).collect();
    for place in &places {
        assert!(!is_displaced(place).await);
    }
    let fifth = waiters.park_within("key", 4);
    assert!(is_displaced(&places[0]).await);
    for place in places[1..].iter().chain([&fifth]) {
        assert!(!is_displaced(place).await);
    }
    // A wake-up still reaches the newest and one that stayed.
    let (newest, older) = (fifth.woken(), places[1].woken());
    waiters.notify(&"key");
    assert!(timeout(SHORT, newest).await.is_ok());
    assert!(timeout(SHORT, older).await.is_ok());
}

#[tokio::test]
async fn a_dropped_place_gives_its_room_back() {
    let waiters = Waiters::new();
    let a = waiters.park_within("key", 2);
    let b = waiters.park_within("key", 2);
    drop(a);
    let c = waiters.park_within("key", 2);
    assert!(!is_displaced(&b).await);
    let d = waiters.park_within("key", 2);
    assert!(is_displaced(&b).await);
    assert!(!is_displaced(&c).await);
    // `b` was displaced, so it was already out of the count: dropping it
    // frees no room, and the next place displaces again.
    drop(b);
    let _e = waiters.park_within("key", 2);
    assert!(is_displaced(&c).await);
    assert!(!is_displaced(&d).await);
}

#[tokio::test]
async fn a_key_stays_open_while_places_change_hands() {
    let waiters = Waiters::new();
    let first = waiters.park_within("key", 1);
    assert!(waiters.is_open(&"key"));
    let second = waiters.park_within("key", 1);
    assert!(is_displaced(&first).await);
    assert!(waiters.is_open(&"key"));
    drop(first);
    assert!(waiters.is_open(&"key"));
    drop(second);
    assert!(!waiters.is_open(&"key"));
}

#[tokio::test]
async fn a_place_taken_without_a_limit_is_never_displaced() {
    let waiters = Waiters::new();
    let plain = [waiters.park("key"), waiters.park("key")];
    let first = waiters.park_within("key", 1);
    // The two plain places are not counted against the limit.
    assert!(!is_displaced(&first).await);
    let second = waiters.park_within("key", 1);
    let _third = waiters.park_within("key", 1);
    for place in &plain {
        assert!(!is_displaced(place).await);
    }
    assert!(is_displaced(&first).await);
    assert!(is_displaced(&second).await);
}

#[tokio::test]
async fn displacing_leaves_other_keys_alone() {
    let waiters = Waiters::new();
    let on_a = waiters.park_within("a", 1);
    let on_b = waiters.park_within("b", 1);
    let _newer = waiters.park_within("a", 1);
    assert!(is_displaced(&on_a).await);
    assert!(!is_displaced(&on_b).await);
    assert!(waiters.is_open(&"b"));
}

#[tokio::test]
async fn a_displaced_place_says_so_whenever_it_is_asked() {
    let waiters = Waiters::new();
    let first = waiters.park_within("key", 1);
    // Displaced before it ever asks: the answer is kept, not passed by.
    let _second = waiters.park_within("key", 1);
    assert!(is_displaced(&first).await);
    assert!(is_displaced(&first).await);
}

#[test]
fn prefer_wait_reads_seconds() {
    assert_eq!(prefer_wait(&prefer("wait=10")), Duration::from_secs(10));
    let among_others = prefer("respond-async, wait=7");
    assert_eq!(prefer_wait(&among_others), Duration::from_secs(7));
}

#[test]
fn prefer_wait_caps_at_25() {
    assert_eq!(prefer_wait(&prefer("wait=25")), Duration::from_secs(25));
    assert_eq!(prefer_wait(&prefer("wait=600")), Duration::from_secs(25));
}

#[test]
fn prefer_wait_is_zero_when_absent_or_malformed() {
    assert_eq!(prefer_wait(&HeaderMap::new()), Duration::ZERO);
    for value in ["wait=abc", "respond-async", "wait=-1", "wait"] {
        assert_eq!(prefer_wait(&prefer(value)), Duration::ZERO, "{value}");
    }
}
