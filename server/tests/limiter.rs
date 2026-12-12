//! The limiter itself (ARCHITECTURE.md §6, §7): a bucket allows its burst
//! and refills with the time it is told, idle buckets are forgotten only
//! once full again, and a network is known only by a salted hash.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::net::SocketAddr;

use axum::http::{HeaderMap, HeaderValue};
use flare_server::error::ApiError;
use flare_server::ratelimit::{Class, Limiter, TABLE};
use flare_server::refusal;
use flare_server::sweeper;
use support::{START, TestCell};
use time::OffsetDateTime;

const FORWARDED: &str = "x-forwarded-for";

/// Whether a check was refused by its bucket.
fn refused(result: Result<(), ApiError>) -> bool {
    matches!(result, Err(ApiError::RateLimited { refusal, .. }) if refusal == refusal::RATE_LIMITED)
}

/// `secs` after a test cell's clock starts.
fn at(secs: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(START + secs).unwrap()
}

/// Headers with these `X-Forwarded-For` lines.
fn forwarded(lines: &[&'static str]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for line in lines {
        headers.append(FORWARDED, HeaderValue::from_static(line));
    }
    headers
}

#[test]
fn limiter_allows_burst_then_refuses() {
    let limiter = Limiter::new();
    for (class, burst, _) in TABLE {
        for _ in 0..*burst {
            assert_eq!(limiter.check(*class, "key", at(0)), Ok(()), "{class:?}");
        }
        assert!(refused(limiter.check(*class, "key", at(0))), "{class:?}");
        // Another key has its own bucket.
        assert_eq!(limiter.check(*class, "other", at(0)), Ok(()), "{class:?}");
    }
}

#[test]
fn limiter_refills_with_time() {
    let limiter = Limiter::new();
    let class = Class::DeviceAdd;
    for _ in 0..5 {
        assert_eq!(limiter.check(class, "key", at(0)), Ok(()));
    }
    assert!(refused(limiter.check(class, "key", at(0))));
    // A day on it is full again, and no fuller than its burst.
    for _ in 0..5 {
        assert_eq!(limiter.check(class, "key", at(86_400)), Ok(()));
    }
    assert!(refused(limiter.check(class, "key", at(86_400))));
    // A clock that goes back gives nothing.
    assert!(refused(limiter.check(class, "key", at(0))));
}

#[test]
fn refill_keeps_remainders_between_checks() {
    let limiter = Limiter::new();
    let check = |secs| limiter.check(Class::DeviceAdd, "key", at(secs));
    for _ in 0..5 {
        assert_eq!(check(0), Ok(()));
    }
    // Six an hour is one every 600 seconds. Half of one is not one, and
    // is not thrown away either.
    assert!(refused(check(300)));
    assert_eq!(check(600), Ok(()));
    assert!(refused(check(601)));
}

#[test]
fn turn_mint_allows_twenty_at_once() {
    let limiter = Limiter::new();
    for _ in 0..20 {
        assert_eq!(limiter.check(Class::TurnMint, "account", at(0)), Ok(()));
    }
    assert!(refused(limiter.check(Class::TurnMint, "account", at(0))));
    assert_eq!(limiter.check(Class::TurnMint, "other", at(0)), Ok(()));
}

#[test]
fn agent_send_uses_the_rate_it_is_given() {
    let limiter = Limiter::new();
    let check = |per_minute, secs| {
        let class = Class::AgentSend { per_minute };
        limiter.check(class, "agent", at(secs))
    };
    assert_eq!(check(2, 0), Ok(()));
    assert_eq!(check(2, 0), Ok(()));
    assert!(refused(check(2, 0)));
    // A new rate is the same bucket: it does not start full.
    assert!(refused(check(5, 0)));
    for _ in 0..5 {
        assert_eq!(check(5, 60), Ok(()));
    }
    assert!(refused(check(5, 60)));
}

#[tokio::test]
async fn drop_idle_removes_old_buckets_only() {
    let cell = TestCell::start_limited().await;
    let limiter = &cell.state.limiter;
    let rate_buckets = || async {
        let results = sweeper::run_once(&cell.state).await;
        let found = results.into_iter().find(|(job, _)| *job == "rate_buckets");
        found.unwrap().1.unwrap()
    };
    assert_eq!(limiter.check(Class::GroupSend, "group", at(0)), Ok(()));
    for _ in 0..5 {
        assert_eq!(limiter.check(Class::DeviceAdd, "account", at(0)), Ok(()));
    }
    cell.advance(11 * 60);
    let now = cell.clock.now();
    assert_eq!(limiter.check(Class::DeviceAdd, "fresh", now), Ok(()));
    // The group's bucket has been full again for minutes: forgetting it
    // gives nothing away.
    assert_eq!(rate_buckets().await, 1);
    assert_eq!(rate_buckets().await, 0);
    // The emptied one is kept until time has filled it: forgotten, it
    // would start full; kept, it has only the one time gave back.
    assert_eq!(limiter.check(Class::DeviceAdd, "account", now), Ok(()));
    assert!(refused(limiter.check(Class::DeviceAdd, "account", now)));
}

#[test]
fn network_key_hides_the_address() {
    let limiter = Limiter::new();
    let key = |limiter: &Limiter, address| limiter.network_key(&forwarded(&[address]), None);
    let one = key(&limiter, "203.0.113.7");
    assert!(!one.contains("203.0.113"));
    // A /24 is one network, and so is a /48.
    assert_eq!(one, key(&limiter, "203.0.113.250"));
    assert_ne!(one, key(&limiter, "203.0.114.7"));
    let six = key(&limiter, "2001:db8:1:2::3");
    assert_eq!(six, key(&limiter, "2001:db8:1:ffff::9"));
    assert_ne!(six, key(&limiter, "2001:db8:2:2::3"));
    // No address is a network of its own.
    let unknown = limiter.network_key(&HeaderMap::new(), None);
    assert_ne!(one, unknown);
    assert_eq!(unknown, limiter.network_key(&HeaderMap::new(), None));
    // The salt is made at start: another cell, or the next start, has
    // another key for the same address.
    assert_ne!(one, key(&Limiter::new(), "203.0.113.7"));
}

#[test]
fn network_key_takes_the_peer_then_the_last_forwarded_address() {
    let limiter = Limiter::new();
    let of = |address| limiter.network_key(&forwarded(&[address]), None);
    let peer = |text: &str| Some(text.parse::<SocketAddr>().unwrap());
    let header = forwarded(&["198.51.100.7"]);
    // A peer with a public address is a client that reached the cell
    // itself: it decides, whatever header it sent.
    let direct = limiter.network_key(&header, peer("203.0.113.7:4000"));
    assert_eq!(direct, of("203.0.113.7"));
    // The proxy is on this machine or in a container beside the cell: its
    // peer address is the machine's or a private one, and the header it
    // wrote decides.
    let proxies = [
        "127.0.0.1:4000",
        "[::1]:4000",
        "[::ffff:127.0.0.1]:4000",
        "172.18.0.3:4000",
        "10.0.0.2:4000",
        "[fd00::3]:4000",
    ];
    for proxy in proxies {
        let behind = limiter.network_key(&header, peer(proxy));
        assert_eq!(behind, of("198.51.100.7"), "{proxy}");
    }
    // A private peer that sent no header is counted by itself, and two
    // such networks are two.
    let bare = |address| limiter.network_key(&HeaderMap::new(), peer(address));
    assert_eq!(bare("10.0.0.2:4000"), bare("10.0.0.9:4000"));
    assert_ne!(bare("10.0.0.2:4000"), bare("10.0.1.2:4000"));
    // The last address is the one the proxy wrote: the first is whatever
    // the client sent.
    assert_eq!(of("203.0.113.7, 198.51.100.7"), of("198.51.100.7"));
    let lines = forwarded(&["198.51.100.7", "192.0.2.1, 203.0.113.7"]);
    assert_eq!(limiter.network_key(&lines, None), of("203.0.113.7"));
    let unknown = limiter.network_key(&HeaderMap::new(), None);
    assert_eq!(of("not an address"), unknown);
    assert_eq!(of("203.0.113.7, unknown"), unknown);
}
