//! Waiters: a place on a key, and a wake-up for whoever holds one
//! (docs/guidelines/delivery.md D5, D18; ARCHITECTURE.md §5). The mailbox
//! stream, link windows and pairings each hold a request open until
//! something changes; this is the one way they park and are woken. Places
//! on a key can be taken within a limit, and then the newest takes the
//! oldest's. It is in this process only, which is enough: what a key names
//! lives on one cell, and a waiter is an open request that ends with the
//! process.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::http::HeaderMap;
use tokio::sync::futures::Notified;
use tokio::sync::{Notify, watch};

/// The longest a request may ask to be held.
const MAX_WAIT: Duration = Duration::from_secs(25);

/// What the places on one key share, and how many they are.
struct Entry {
    notify: Arc<Notify>,
    parked: usize,
    /// The places taken within a limit and not yet displaced, oldest
    /// first. Each can be told that a newer one took its place.
    within: VecDeque<watch::Sender<bool>>,
}

/// Places held on keys. Clones share one table. A key has an entry only
/// while someone holds a place on it.
#[derive(Clone)]
pub struct Waiters<K>(Arc<Mutex<HashMap<K, Entry>>>);

impl<K> Default for Waiters<K> {
    fn default() -> Self {
        Waiters(Arc::new(Mutex::new(HashMap::new())))
    }
}

impl<K: Eq + Hash + Clone> Waiters<K> {
    pub fn new() -> Self {
        Self::default()
    }

    /// The table. The lock is never held across an `.await`.
    fn entries(&self) -> MutexGuard<'_, HashMap<K, Entry>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes a place on `key`, held until the returned value is dropped,
    /// however that comes about.
    pub fn park(&self, key: K) -> Parked<K> {
        self.place(key, None)
    }

    /// Takes a place on `key` among at most `limit` taken this way; when
    /// they are already `limit`, the oldest is displaced and this one takes
    /// its place (D18). A displaced place is still held, and the key still
    /// open, until it is dropped. Places taken with `park` are not counted
    /// and are never displaced. A `limit` of 0 is read as 1.
    pub fn park_within(&self, key: K, limit: usize) -> Parked<K> {
        self.place(key, Some(limit))
    }

    fn place(&self, key: K, limit: Option<usize>) -> Parked<K> {
        let (notify, displaced) = {
            let mut entries = self.entries();
            let entry = entries.entry(key.clone()).or_insert_with(|| Entry {
                notify: Arc::new(Notify::new()),
                parked: 0,
                within: VecDeque::new(),
            });
            entry.parked += 1;
            let displaced = limit.map(|limit| {
                // Room for this one: the oldest give way until it fits.
                let over = (entry.within.len() + 1).saturating_sub(limit.max(1));
                for oldest in entry.within.drain(..over) {
                    oldest.send_replace(true);
                }
                let signal = watch::Sender::new(false);
                entry.within.push_back(signal.clone());
                signal
            });
            (Arc::clone(&entry.notify), displaced)
        };
        Parked {
            waiters: self.clone(),
            key,
            notify,
            displaced,
        }
    }

    /// Wakes every wake-up taken on `key` and not yet woken. With nobody
    /// parked nothing happens and nothing is remembered: a wake is a hint
    /// to look again, and whoever parks later looks first.
    pub fn notify(&self, key: &K) {
        if let Some(entry) = self.entries().get(key) {
            entry.notify.notify_waiters();
        }
    }

    /// Whether anyone holds a place on `key`.
    pub fn is_open(&self, key: &K) -> bool {
        self.entries().contains_key(key)
    }
}

/// One place on a key.
pub struct Parked<K: Eq + Hash + Clone> {
    waiters: Waiters<K>,
    key: K,
    notify: Arc<Notify>,
    /// This place's own signal; `None` for a place taken with `park`.
    displaced: Option<watch::Sender<bool>>,
}

impl<K: Eq + Hash + Clone> Parked<K> {
    /// The next wake-up on the key, counted from this call: a notify that
    /// comes after it is not missed, whenever the returned future is
    /// awaited. Take it BEFORE reading what the wake-up is about, and await
    /// it after (D5); a wake-up taken after the read misses whatever
    /// changed in between.
    pub fn woken(&self) -> Notified<'_> {
        self.notify.notified()
    }

    /// Resolves once a newer place has taken this one's (D18), at once if
    /// it already has, and as often as it is asked. Never for a place taken
    /// with `park`. Whoever is displaced drops its place.
    pub async fn displaced(&self) {
        let Some(signal) = &self.displaced else {
            return std::future::pending().await;
        };
        let mut asked = signal.subscribe();
        // An error would mean the sender is gone, and `self` holds it.
        let _ = asked.wait_for(|displaced| *displaced).await;
    }
}

impl<K: Eq + Hash + Clone> Drop for Parked<K> {
    fn drop(&mut self) {
        let mut entries = self.waiters.entries();
        if let Some(entry) = entries.get_mut(&self.key) {
            // A place that was displaced is no longer in the list; one
            // that was not gives its room back.
            if let Some(mine) = &self.displaced {
                entry.within.retain(|other| !other.same_channel(mine));
            }
            entry.parked -= 1;
            if entry.parked == 0 {
                entries.remove(&self.key);
            }
        }
    }
}

/// Counted places on keys, with no wake-up and no displacing: a place is
/// refused once a key has `limit`. Clones share one table. The mailbox
/// stream holds one for each response body that is alive, which may outlive
/// the stream that filled it.
#[derive(Clone)]
pub struct Places<K>(Arc<Mutex<HashMap<K, usize>>>);

impl<K> Default for Places<K> {
    fn default() -> Self {
        Places(Arc::new(Mutex::new(HashMap::new())))
    }
}

impl<K: Eq + Hash + Clone> Places<K> {
    fn counts(&self) -> MutexGuard<'_, HashMap<K, usize>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A place on `key`, or `None` when it has `limit` already.
    pub fn take(&self, key: K, limit: usize) -> Option<Place<K>> {
        let mut counts = self.counts();
        let count = counts.entry(key.clone()).or_insert(0);
        if *count >= limit {
            return None;
        }
        *count += 1;
        Some(Place {
            places: self.clone(),
            key,
        })
    }

    /// How many places `key` has.
    pub fn count(&self, key: &K) -> usize {
        self.counts().get(key).copied().unwrap_or(0)
    }
}

/// One counted place, given back when dropped.
pub struct Place<K: Eq + Hash + Clone> {
    places: Places<K>,
    key: K,
}

impl<K: Eq + Hash + Clone> Drop for Place<K> {
    fn drop(&mut self) {
        let mut counts = self.places.counts();
        if let Some(count) = counts.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.key);
            }
        }
    }
}

/// How long a request asks to be held: the `wait=N` of its `Prefer` header
/// (RFC 7240), in seconds, at most 25. Zero when it does not ask.
pub fn prefer_wait(headers: &HeaderMap) -> Duration {
    let values = headers.get_all("prefer").iter();
    let seconds = values
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .find_map(|preference| preference.trim().strip_prefix("wait=")?.parse().ok());
    seconds.map_or(Duration::ZERO, |seconds| {
        Duration::from_secs(seconds).min(MAX_WAIT)
    })
}
