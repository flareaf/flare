//! The outbox: what this cell owes its peers, in order (docs/guidelines/cells.md C9, C10).
//!
//! A row is one hand-off for one peer, written in the transaction that
//! accepted what it carries: the bytes once and the references of every
//! mailbox on that peer they are for. One group's rows for a peer are
//! delivered in order; groups do not wait on each other. Only this module,
//! `outbox/held.rs`, which keeps what the outbox holds within its caps
//! (D19), `outbox/store.rs`, which reads and deletes rows, and
//! `outbox/apply.rs`, which receives a peer's hand-off, touch `outbox`,
//! `outbox_held` and `handed_members`.

pub mod apply;
mod held;
mod store;

use std::sync::Arc;

use async_trait::async_trait;
use rusqlite::{Transaction, params};

use super::{SqliteStore, StoreError, StoreResult};
use crate::MAX_BODY;
use crate::api::delivery::cells::{Handoff, HandoffItem, HandoffNotice, NoticeKind};
use crate::api::delivery::mailbox::ItemKind;
use crate::auth::tokens::{b64, random};

pub use self::apply::{Applied, Carried};
pub(crate) use self::apply::{notify_homes_tx, release_device_tx};

/// What the outbox holds for one peer unless `FLARE_OUTBOX_MAX_BYTES` says
/// otherwise: 1 GiB.
pub const OUTBOX_MAX_BYTES: u64 = 1 << 30;

/// One row as the loop sends it: the first of its group's rows for a peer.
pub struct OutboxRow {
    pub id: i64,
    pub peer_host: String,
    pub group_id: String,
    /// The row's `Idempotency-Key`.
    pub key: String,
    /// The JSON of one `Handoff`.
    pub body: Vec<u8>,
    /// How many times it was tried.
    pub attempts: u32,
}

/// What the outbox may take in one transaction: rows only for the peers
/// the peers file lists (C10), and for each at most `peer_max` bytes; and
/// the message rows it dropped to stay within that, by peer.
pub(crate) struct Room {
    peers: Arc<[String]>,
    peer_max: i64,
    dropped: Vec<(String, u64)>,
}

impl Room {
    fn is_peer(&self, host: &str) -> bool {
        self.peers
            .iter()
            .any(|peer| peer.eq_ignore_ascii_case(host))
    }

    /// One `handoff_dropped` line for each peer that lost rows, once the
    /// transaction that dropped them committed.
    pub(crate) fn log(&self) {
        for (cell, count) in &self.dropped {
            let (cell, count) = (cell.as_str(), *count);
            tracing::warn!(code = "handoff_dropped", cell, count, "outbox");
        }
    }
}

impl SqliteStore {
    /// Sets the peers the outbox holds rows for and what it holds for each.
    pub fn with_outbox(mut self, peers: Vec<String>, peer_max_bytes: u64) -> Self {
        self.outbox_peers = peers.into();
        self.outbox_max_bytes = i64::try_from(peer_max_bytes).unwrap_or(i64::MAX);
        self
    }

    pub(crate) fn room(&self) -> Room {
        Room {
            peers: Arc::clone(&self.outbox_peers),
            peer_max: self.outbox_max_bytes,
            dropped: Vec::new(),
        }
    }
}

/// An outbox row's `message` for a row that carries a message: the only
/// rows dropped when the outbox is full.
const MESSAGE: i64 = 1;
/// An outbox row's `message` for a membership notice: the only rows never
/// expired for their age (migration 0027).
pub(super) const NOTICE: i64 = 2;
/// An outbox row's `message` for a commit or a welcome.
const OTHER: i64 = 0;

/// Puts one hand-off for `peer_host` at the end of its group's queue, under
/// a key of 16 random bytes, and counts its bytes as held. `message` is
/// [`MESSAGE`], [`NOTICE`] or [`OTHER`].
fn outbox_put_tx(
    tx: &Transaction<'_>,
    (peer_host, group_id): (&str, &str),
    body: &[u8],
    message: i64,
    now: i64,
) -> StoreResult<()> {
    let key = b64(&random::<16>());
    let sql = "INSERT INTO outbox (peer_host, group_id, key, body, next_at, enqueued_at, message) \
               VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)";
    tx.execute(sql, params![peer_host, group_id, key, body, now, message])?;
    let size = i64::try_from(body.len()).unwrap_or(i64::MAX);
    held::held_add_tx(tx, peer_host, group_id, size)
}

/// Puts one notice about `refs` of `group_id` for `peer_host`, unless it is
/// no peer. A notice is never dropped, nor expired for its age: it waits
/// until it is delivered or set aside, or its peer leaves the peers file.
pub(crate) fn notice_tx(
    tx: &Transaction<'_>,
    room: &Room,
    (peer_host, group_id): (&str, &str),
    kind: NoticeKind,
    refs: Vec<String>,
    now: i64,
) -> StoreResult<()> {
    if !room.is_peer(peer_host) {
        return Ok(());
    }
    let handoff = Handoff {
        group_id: group_id.to_owned(),
        items: Vec::new(),
        notice: Some(HandoffNotice {
            kind,
            member_refs: refs,
        }),
    };
    let body = serde_json::to_vec(&handoff).map_err(|_| StoreError::Task)?;
    outbox_put_tx(tx, (peer_host, group_id), &body, NOTICE, now)
}

/// Hands `bytes` of `kind` to every one of `refs` on the peer `host`, in as
/// many rows as their references need, unless it is no peer. Then, past
/// the group's or the peer's cap, the oldest message rows go (D19).
pub(crate) fn hand_off_tx(
    tx: &Transaction<'_>,
    room: &mut Room,
    (host, group): (&str, &str),
    refs: &[String],
    (kind, bytes): (ItemKind, &[u8]),
    now: i64,
) -> StoreResult<()> {
    if !room.is_peer(host) {
        return Ok(());
    }
    let message = if kind == ItemKind::Message {
        MESSAGE
    } else {
        OTHER
    };
    for body in handoff_bodies(group, refs, kind, bytes)? {
        outbox_put_tx(tx, (host, group), &body, message, now)?;
    }
    let dropped = held::make_room_tx(tx, host, group, room.peer_max)?;
    if dropped > 0 {
        match room.dropped.iter_mut().find(|(known, _)| known == host) {
            Some((_, count)) => *count += dropped,
            None => room.dropped.push((host.to_owned(), dropped)),
        }
    }
    Ok(())
}

/// `(member_ref, cell_host)` pairs grouped by host, each host once, in the
/// order its first reference came.
pub(crate) fn by_host(pairs: Vec<(String, String)>) -> Vec<(String, Vec<String>)> {
    let mut hosts: Vec<(String, Vec<String>)> = Vec::new();
    for (reference, host) in pairs {
        match hosts.iter_mut().find(|(known, _)| *known == host) {
            Some((_, refs)) => refs.push(reference),
            None => hosts.push((host, vec![reference])),
        }
    }
    hosts
}

/// The bodies that carry `bytes` to every one of `refs` on one peer, in
/// order: each a `Handoff` with one item, the ciphertext once and as many
/// references as fit while its JSON stays within `MAX_BODY`. `Full` when
/// not even one reference fits beside the bytes.
fn handoff_bodies(
    group: &str,
    refs: &[String],
    kind: ItemKind,
    bytes: &[u8],
) -> StoreResult<Vec<Vec<u8>>> {
    let mut handoff = Handoff {
        group_id: group.to_owned(),
        items: vec![HandoffItem {
            member_refs: Vec::new(),
            kind,
            ciphertext: b64(bytes),
        }],
        notice: None,
    };
    let encode = |handoff: &Handoff| serde_json::to_vec(handoff).map_err(|_| StoreError::Task);
    // The JSON with no reference; each one adds its quoted text and, after
    // the first, a comma.
    let empty = encode(&handoff)?.len();
    let mut bodies = Vec::new();
    let mut start = 0;
    while start < refs.len() {
        let mut size = empty;
        let mut end = start;
        while end < refs.len() {
            let quoted = serde_json::to_string(&refs[end]).map_err(|_| StoreError::Task)?;
            let more = quoted.len() + usize::from(end > start);
            if size + more > MAX_BODY {
                break;
            }
            size += more;
            end += 1;
        }
        if end == start {
            return Err(StoreError::Full);
        }
        if let Some(item) = handoff.items.first_mut() {
            item.member_refs = refs[start..end].to_vec();
        }
        bodies.push(encode(&handoff)?);
        start = end;
    }
    Ok(bodies)
}

#[async_trait]
pub trait OutboxStore: Send + Sync {
    /// The hosts the outbox holds rows for, sorted.
    async fn outbox_hosts(&self) -> StoreResult<Vec<String>>;

    /// For each group with rows for `peer_host`, the id of its first row,
    /// only if that row is due at `now`; oldest first.
    async fn outbox_heads(&self, peer_host: String, now: i64) -> StoreResult<Vec<(i64, String)>>;

    /// The rows of `ids` that are still there, in that order.
    async fn outbox_rows(&self, ids: Vec<i64>) -> StoreResult<Vec<OutboxRow>>;

    /// Deletes the row.
    async fn outbox_done(&self, id: i64) -> StoreResult<()>;

    /// Sets the row's attempts and when it is tried next. With
    /// `Some(now)` it keeps a `refused_since` that is set and else sets it
    /// to `now`; with `None` it clears it. Returns `refused_since` as it
    /// then stands.
    async fn outbox_retry(
        &self,
        id: i64,
        attempts: u32,
        next_at: i64,
        refused_at: Option<i64>,
    ) -> StoreResult<Option<i64>>;

    /// Deletes the rows enqueued before `before`, except membership
    /// notices, and returns how many.
    async fn outbox_expire(&self, before: i64) -> StoreResult<u64>;

    /// When the oldest row was enqueued.
    async fn outbox_oldest(&self) -> StoreResult<Option<i64>>;

    /// What `from_host` answered to a hand-off of the group: writes the
    /// device of each `(member_ref, device_id)` whose member row is of
    /// `from_host`, when `device_id` is a device homed there; and marks
    /// `left` at `now` each of `welcomed`, the references the hand-off
    /// welcomed, that `members` does not name (C10).
    async fn members_reported(
        &self,
        group_id: String,
        from_host: String,
        members: Vec<(String, String)>,
        welcomed: Vec<String>,
        now: i64,
    ) -> StoreResult<()>;

    /// The references under which a group homed elsewhere welcomed this
    /// cell's device; empty when none did.
    async fn handed_refs(&self, group_id: String, device_id: String) -> StoreResult<Vec<String>>;

    /// Of `refs`, those a welcome of the group handed to a device here,
    /// each with the device's address.
    async fn handed_devices(
        &self,
        group_id: String,
        refs: Vec<String>,
    ) -> StoreResult<Vec<(String, String)>>;

    /// Applies a peer's hand-off once per `(from_host, key)`: the mailboxes
    /// it queued in, how many references reached nothing, and the devices
    /// its welcomes reached. `None` for a replay, which did nothing.
    async fn handoff_apply(
        &self,
        from_host: String,
        key: String,
        handoff: Applied,
        now: i64,
    ) -> StoreResult<Option<(Vec<i64>, u64, Vec<(String, String)>)>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refs(n: usize) -> Vec<String> {
        (0..n)
            .map(|i| format!("{i:0>40}{}@{}", "r".repeat(200), "h".repeat(49)))
            .collect()
    }

    #[test]
    fn a_hand_off_is_split_when_its_references_do_not_fit() -> StoreResult<()> {
        let named = refs(8000);
        assert_eq!(named[0].len(), 290);
        let bytes = vec![7u8; 1000];
        let bodies = handoff_bodies("g@c1.test", &named, ItemKind::Message, &bytes)?;
        assert!(bodies.len() > 1);
        let mut seen = Vec::new();
        for body in &bodies {
            assert!(body.len() <= MAX_BODY);
            let handoff: Handoff = serde_json::from_slice(body).map_err(|_| StoreError::Task)?;
            assert_eq!(handoff.items.len(), 1);
            let item = &handoff.items[0];
            assert_eq!(item.ciphertext, b64(&bytes));
            seen.extend(item.member_refs.iter().cloned());
        }
        assert_eq!(seen, named);
        let one = handoff_bodies("g@c1.test", &refs(100), ItemKind::Message, &bytes)?;
        assert_eq!(one.len(), 1);
        Ok(())
    }
}
