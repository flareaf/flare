//! Rate limits (ARCHITECTURE.md §6, §7, D15; docs/guidelines/delivery.md
//! D4): token buckets in memory, one set per cell, lost at a restart. A
//! caller names a class and a key and gives the time; nothing here knows a
//! route, an account or a group, reads a clock or starts a task. An address
//! is used once, to make the key of its network, and is never kept: the key
//! is a hash salted with bytes made at start.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, MutexGuard, PoisonError};

use axum::http::HeaderMap;
use time::OffsetDateTime;

use crate::auth::tokens::{b64, random, sha256};
use crate::error::ApiError;
use crate::refusal;

mod classes;

use classes::CLASSES;
pub use classes::{Class, TABLE, burst};

/// One token, in the parts a bucket counts in: with 3600 to a token, a
/// refill of `per hour` tokens is that many parts each second, exactly.
const TOKEN: u64 = 3600;
/// The least time a bucket is kept after it was last touched.
const KEPT_SECS: i64 = 600;

/// What `bytes` cost against `GroupBytes` and `BlobReadBytes`: KiB, rounded
/// up.
pub fn kib(bytes: usize) -> u32 {
    u32::try_from(bytes.div_ceil(1024)).unwrap_or(u32::MAX)
}

/// What `bytes` cost against `BlobBytes` and `BlobBytesNetwork`: MiB,
/// rounded up.
pub fn mib(bytes: u64) -> u32 {
    u32::try_from(bytes.div_ceil(1 << 20)).unwrap_or(u32::MAX)
}

/// What one key has left, and when that was last brought up to date.
struct Bucket {
    /// In 3600ths of a token.
    level: u64,
    /// Unix seconds.
    touched: i64,
}

/// Brings `bucket` up to `now`: whole seconds since the last touch, and the
/// touch moves by exactly those, so what a part of a token is worth is
/// never lost.
fn refill(bucket: &mut Bucket, now: i64, per_hour: u32, full: u64) {
    let elapsed = u64::try_from(now - bucket.touched).unwrap_or(0);
    if elapsed > 0 {
        let back = elapsed.saturating_mul(u64::from(per_hour));
        bucket.level = bucket.level.saturating_add(back).min(full);
        bucket.touched = now;
    }
}

type Buckets = [HashMap<String, Bucket>; CLASSES];

/// Every bucket of a cell.
pub struct Limiter {
    salt: [u8; 32],
    /// Each class's burst and hourly refill, by its index. A class the
    /// table leaves out has none and is always refused.
    rates: [(u32, u32); CLASSES],
    buckets: Mutex<Buckets>,
}

impl Default for Limiter {
    fn default() -> Self {
        Self::new()
    }
}

impl Limiter {
    /// A limiter with the rates of `TABLE`.
    pub fn new() -> Limiter {
        Limiter::with_table(TABLE)
    }

    pub fn with_table(table: &[(Class, u32, u32)]) -> Limiter {
        let mut rates = [(0, 0); CLASSES];
        for (class, burst, per_hour) in table {
            rates[class.index()] = (*burst, *per_hour);
        }
        Limiter {
            salt: random(),
            rates,
            buckets: Mutex::new(std::array::from_fn(|_| HashMap::new())),
        }
    }

    /// The buckets. The lock is never held across an `.await`.
    fn buckets(&self) -> MutexGuard<'_, Buckets> {
        self.buckets.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A class's burst and the tokens it gets back in an hour.
    fn rate(&self, class: Class) -> (u32, u32) {
        match class {
            Class::AgentSend { per_minute } => (per_minute, per_minute.saturating_mul(60)),
            listed => self.rates[listed.index()],
        }
    }

    /// Takes one token from the bucket of `key`, or refuses. `now` is the
    /// only time it knows. A refusal says, in `Retry-After`, the whole
    /// seconds until the bucket holds what this request needs: for one
    /// token, until it gives one back.
    pub fn check(&self, class: Class, key: &str, now: OffsetDateTime) -> Result<(), ApiError> {
        self.check_cost(class, key, 1, now)
    }

    /// Takes `cost` tokens from the bucket of `key`, or none and refuses.
    pub fn check_cost(
        &self,
        class: Class,
        key: &str,
        cost: u32,
        now: OffsetDateTime,
    ) -> Result<(), ApiError> {
        self.check_cost_leaving(class, key, cost, 0, now)
    }

    /// The same, refusing when fewer than `keep` tokens would be left: what
    /// one use leaves for another that shares the bucket.
    pub fn check_cost_leaving(
        &self,
        class: Class,
        key: &str,
        cost: u32,
        keep: u32,
        now: OffsetDateTime,
    ) -> Result<(), ApiError> {
        let (burst, per_hour) = self.rate(class);
        let full = u64::from(burst) * TOKEN;
        let cost = u64::from(cost) * TOKEN;
        let keep = u64::from(keep) * TOKEN;
        let now = now.unix_timestamp();
        let mut buckets = self.buckets();
        let of_class = &mut buckets[class.index()];
        // Looked up by the borrowed key: only a new bucket copies it.
        let bucket = match of_class.get_mut(key) {
            Some(bucket) => bucket,
            None => of_class.entry(key.to_owned()).or_insert(Bucket {
                level: full,
                touched: now,
            }),
        };
        refill(bucket, now, per_hour, full);
        if bucket.level < cost.saturating_add(keep) {
            // `per_hour` parts come back each second; `refill` adds whole
            // seconds, so the wait is rounded up.
            let need = cost.saturating_add(keep).min(full);
            let missing = need.saturating_sub(bucket.level);
            let retry_after = match per_hour {
                0 => 3600,
                rate => missing.div_ceil(u64::from(rate)).max(1),
            };
            let retry_after = u32::try_from(retry_after).unwrap_or(u32::MAX);
            return Err(ApiError::RateLimited {
                refusal: refusal::RATE_LIMITED,
                retry_after,
            });
        }
        bucket.level -= cost;
        Ok(())
    }

    /// Gives back `cost` tokens taken from the bucket of `key` and not used,
    /// up to its burst: what a read that ended early did not serve.
    pub fn refund(&self, class: Class, key: &str, cost: u32, now: OffsetDateTime) {
        let (burst, per_hour) = self.rate(class);
        let full = u64::from(burst) * TOKEN;
        let mut buckets = self.buckets();
        if let Some(bucket) = buckets[class.index()].get_mut(key) {
            refill(bucket, now.unix_timestamp(), per_hour, full);
            let back = u64::from(cost) * TOKEN;
            bucket.level = bucket.level.saturating_add(back).min(full);
        }
    }

    /// The key of the network a request comes from. The proxy that ends TLS
    /// runs on the cell's own machine (D15), beside the cell or in its own
    /// container, so a peer on this machine or a private network is the
    /// proxy, and the client is the last address of `X-Forwarded-For`, the
    /// one the proxy wrote. A peer with a public address is a client that
    /// reached the cell itself, and no header of its own choosing is
    /// believed. IPv4 counts by /24 and IPv6 by /48. The address goes no
    /// further than this function: the key is a salted hash, and another
    /// start gives another.
    pub fn network_key(&self, headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
        let peer = peer.map(|peer| peer.ip().to_canonical());
        let address = match peer {
            Some(client) if !may_be_proxy(&client) => Some(client),
            // Without a header the peer is all there is to count by.
            _ => forwarded(headers).or(peer),
        };
        let mut salted = self.salt.to_vec();
        match address {
            Some(IpAddr::V4(address)) => salted.extend_from_slice(&address.octets()[..3]),
            Some(IpAddr::V6(address)) => salted.extend_from_slice(&address.octets()[..6]),
            None => salted.extend_from_slice(b"unknown"),
        }
        b64(&sha256(&salted))
    }

    /// Forgets the buckets that time has filled again, and returns how
    /// many. A forgotten key starts full, so a bucket goes only when that
    /// gives it nothing: ten minutes after its last touch, or as long as an
    /// empty one takes to fill, whichever is longer.
    pub fn drop_idle(&self, now: OffsetDateTime) -> u64 {
        let now = now.unix_timestamp();
        let mut dropped = 0;
        let mut buckets = self.buckets();
        for (index, of_class) in buckets.iter_mut().enumerate() {
            let (burst, per_hour) = self.rates[index];
            // An agent's bucket has no row and fills in a minute.
            let fills = (i64::from(burst) * 3600).checked_div(i64::from(per_hour));
            let kept = fills.unwrap_or(0).max(KEPT_SECS);
            let before = of_class.len();
            of_class.retain(|_, bucket| now - bucket.touched < kept);
            dropped += before - of_class.len();
        }
        u64::try_from(dropped).unwrap_or(u64::MAX)
    }
}

/// Whether a peer can be the proxy in front of the cell: an address of
/// this machine, or of a private network such as the one containers share.
fn may_be_proxy(peer: &IpAddr) -> bool {
    match peer {
        IpAddr::V4(peer) => peer.is_loopback() || peer.is_private() || peer.is_link_local(),
        IpAddr::V6(peer) => {
            peer.is_loopback() || peer.is_unique_local() || peer.is_unicast_link_local()
        }
    }
}

/// The last address of `X-Forwarded-For`: the last element of the last
/// line. Anything before it is what a client chose to send.
fn forwarded(headers: &HeaderMap) -> Option<IpAddr> {
    let last = headers.get_all("x-forwarded-for").iter().next_back()?;
    let element = last.to_str().ok()?.rsplit(',').next()?;
    let address: IpAddr = element.trim().parse().ok()?;
    Some(address.to_canonical())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refund_gives_back_what_was_not_used_up_to_the_burst() {
        let limiter = Limiter::with_table(&[(Class::BlobReadBytes, 100, 0)]);
        let now = OffsetDateTime::UNIX_EPOCH;
        let class = Class::BlobReadBytes;
        assert_eq!(limiter.check_cost(class, "net", 80, now), Ok(()));
        assert!(limiter.check_cost(class, "net", 30, now).is_err());
        limiter.refund(class, "net", 50, now);
        assert_eq!(limiter.check_cost(class, "net", 70, now), Ok(()));
        assert!(limiter.check_cost(class, "net", 1, now).is_err());
        // Never above the burst, and nothing for a bucket never taken from.
        limiter.refund(class, "net", 500, now);
        assert!(limiter.check_cost(class, "net", 101, now).is_err());
        assert_eq!(limiter.check_cost(class, "net", 100, now), Ok(()));
        limiter.refund(class, "other", 5, now);
        assert!(limiter.check_cost(class, "other", 101, now).is_err());
    }

    fn waits(result: Result<(), ApiError>) -> Option<u32> {
        match result {
            Err(ApiError::RateLimited {
                refusal: refusal::RATE_LIMITED,
                retry_after,
            }) => Some(retry_after),
            _ => None,
        }
    }

    #[test]
    fn a_refusal_says_when_one_token_is_back() {
        let class = Class::HandleChange;
        let limiter = Limiter::with_table(&[(class, 3, 1), (Class::PublicRead, 600, 36_000)]);
        let at = |secs| OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(secs);
        for _ in 0..3 {
            assert_eq!(limiter.check(class, "key", at(0)), Ok(()));
        }
        assert_eq!(waits(limiter.check(class, "key", at(0))), Some(3600));
        assert_eq!(waits(limiter.check(class, "key", at(1800))), Some(1800));
        assert_eq!(waits(limiter.check(class, "key", at(3599))), Some(1));
        assert_eq!(limiter.check(class, "key", at(3600)), Ok(()));

        // A tenth of a second a token: the wait is never 0.
        for _ in 0..600 {
            assert_eq!(limiter.check(Class::PublicRead, "net", at(0)), Ok(()));
        }
        let refused = limiter.check(Class::PublicRead, "net", at(0));
        assert_eq!(waits(refused), Some(1));
    }

    #[test]
    fn a_costly_refusal_says_when_its_cost_is_back() {
        let class = Class::BlobReadBytes;
        let limiter = Limiter::with_table(&[(class, 100, 3600)]);
        let now = OffsetDateTime::UNIX_EPOCH;
        assert_eq!(limiter.check_cost(class, "net", 80, now), Ok(()));
        assert_eq!(waits(limiter.check_cost(class, "net", 50, now)), Some(30));
        let kept = limiter.check_cost_leaving(class, "net", 50, 10, now);
        assert_eq!(waits(kept), Some(40));
        // More than the bucket holds: when it is full.
        assert_eq!(waits(limiter.check_cost(class, "net", 500, now)), Some(80));
    }
}
