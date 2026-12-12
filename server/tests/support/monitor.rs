//! The owner's monitor, the test side of K6 (docs/guidelines/keys.md K5, K6;
//! decision 42): it keeps the size it verified, its frontier and head,
//! takes every page from there to the head, keeps what it read only once
//! the head's root checks, and judges the leaves at the owner's slot
//! against the account's own acts.

use axum::http::StatusCode;
use ed25519_dalek::VerifyingKey;
use flare_server::keylog::leaf::{self, Kind, LEAF_LABEL, Leaf, WIRE_LEN};
use flare_server::keylog::tree::{self, Hash};
use flare_vrf::PublicKey;
use serde_json::Value;

use flare_server::keylog::log::SETTLE_SECS;

use super::TestCell;
use super::client::TestClient;
use super::keylog::{
    directory_key, from_wire, get, merge, pin_vrf_key, root_of, take_handle, taken_slot, try_bytes,
    verify_head,
};

/// What the owner's monitor found at its slot.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Leaves at the slot the owner did not make.
    pub foreign: Vec<u64>,
    /// Tombstones at the slot the account did not ask for: of 32 zero
    /// bytes, or of its own commitment out of its order. The server freed
    /// the handle.
    pub server_tombstones: Vec<u64>,
    /// Leaves of kind 4 after the first.
    pub foreign_keys: Vec<u64>,
}

/// A leaf the monitor read: its slot, and the leaf when its kind is one
/// of 1 to 4.
pub type Seen = (u64, [u8; 32], Option<Leaf>);

/// The owner's monitor: the size it last verified, the frontier of it,
/// the head, the VRF key of the log's first leaf, and how many leaves a
/// page it asks for holds.
pub struct Monitor {
    pub size: u64,
    pub frontier: Vec<Hash>,
    pub head: Value,
    pub vrf_key: PublicKey,
    pub cell_key: VerifyingKey,
    pub page: u64,
}

impl Monitor {
    /// A monitor with the key pinned, that has verified nothing yet.
    pub async fn start(cell: &TestCell, cell_key: VerifyingKey) -> Monitor {
        let vrf_key = pin_vrf_key(cell, &cell_key).await;
        Monitor {
            size: 0,
            frontier: Vec::new(),
            head: Value::Null,
            vrf_key,
            cell_key,
            page: 1024,
        }
    }

    /// Takes every page from the kept size to the head, each checked: its
    /// head signed and naming the pinned key, no older than an hour by the
    /// cell's clock (the device's own, in a test), no smaller than the kept
    /// one, and the leaves leading from the kept frontier to its root. The
    /// size, frontier and head are kept only once a page reaches the head
    /// and its root checks: an error keeps the ones verified before, and
    /// the next call reads the same leaves again.
    pub async fn catch_up(&mut self, cell: &TestCell) -> Result<Vec<Seen>, &'static str> {
        let mut found = Vec::new();
        let (mut at, mut frontier) = (self.size, self.frontier.clone());
        loop {
            let path = format!("/v1/key-log/leaves?start={at}&count={}", self.page);
            let page = get(cell, &path).await;
            if page.status != StatusCode::OK {
                return Err("page refused");
            }
            let page = page.json();
            let head = &page["head"];
            let checked = verify_head(head, &self.cell_key, Some(&self.vrf_key));
            let (size, root, as_of) = checked.ok_or("head")?;
            if size < self.size {
                return Err("smaller head");
            }
            if (cell.clock.unix() - as_of).abs() > 3600 {
                return Err("stale head");
            }
            let leaves = page["leaves"].as_array().ok_or("leaves")?;
            for wire in leaves {
                let wire: [u8; WIRE_LEN] = try_bytes(wire).ok_or("leaf")?;
                // Over the wire bytes as served, whatever the kind.
                let data = [LEAF_LABEL, &wire[..]].concat();
                let hashed = merge(at, frontier, &[tree::leaf_hash(&data)]);
                frontier = hashed.ok_or("frontier")?;
                let slot: [u8; 32] = wire[1..33].try_into().map_err(|_| "leaf")?;
                found.push((at, slot, from_wire(&wire)));
                at += 1;
            }
            if at == size {
                if root_of(&frontier) != root {
                    return Err("root");
                }
                (self.size, self.frontier, self.head) = (at, frontier, head.clone());
                return Ok(found);
            }
            if leaves.is_empty() {
                return Err("no leaves");
            }
        }
    }

    /// The leaves at `slot` from position `from`, judged against `acts`,
    /// the account's own takes (`Kind::Binding`) and frees
    /// (`Kind::Tombstone`) of the handle since `from`, in order: a leaf
    /// with its commitment that is its next act is its own; a binding out
    /// of order, or of another commitment, is foreign; a tombstone of 32
    /// zero bytes, or its own one out of order, is the server freeing the
    /// handle; a leaf of an unknown kind is foreign. And every leaf of
    /// kind 4 after the first.
    pub fn report(
        leaves: &[Seen],
        (slot, from): ([u8; 32], u64),
        (opening, identity_key): ([u8; 32], [u8; 32]),
        acts: &[Kind],
    ) -> Report {
        let mut report = Report::default();
        let binding = leaf::commitment(&opening, &identity_key);
        let tombstone = leaf::tombstone_commitment(&opening, &identity_key);
        let mut acts = acts.iter().peekable();
        for (index, at, leaf) in leaves {
            if leaf.as_ref().is_some_and(|leaf| leaf.kind == Kind::Key) && *index > 0 {
                report.foreign_keys.push(*index);
            }
            if *at != slot || *index < from {
                continue;
            }
            let Some(leaf) = leaf else {
                report.foreign.push(*index);
                continue;
            };
            let next = acts.peek().copied();
            match (leaf.kind, leaf.commitment) {
                (Kind::Binding, made) if made == binding && next == Some(&Kind::Binding) => {
                    acts.next();
                }
                (Kind::Tombstone, made) if made == tombstone && next == Some(&Kind::Tombstone) => {
                    acts.next();
                }
                (Kind::Tombstone, made) if made == [0; 32] || made == tombstone => {
                    report.server_tombstones.push(*index);
                }
                _ => report.foreign.push(*index),
            }
        }
        report
    }
}

/// A monitor of `cell` that has verified the settled log, and what it read.
pub async fn watching(cell: &TestCell) -> (Monitor, Vec<Seen>) {
    cell.advance(SETTLE_SECS);
    let mut monitor = Monitor::start(cell, directory_key(cell).await).await;
    let leaves = monitor.catch_up(cell).await.unwrap();
    (monitor, leaves)
}

/// Takes `handle` for `client` and answers its slot as the take proved it.
pub async fn take(
    cell: &TestCell,
    monitor: &Monitor,
    client: &TestClient,
    handle: &str,
) -> [u8; 32] {
    let taken = take_handle(cell, client, handle).await;
    assert_eq!(taken.status, StatusCode::OK);
    taken_slot(&taken.json(), handle, &monitor.vrf_key).unwrap()
}

/// The leaves at `slot`: their kinds, the unknown ones left out.
pub fn kinds_at(leaves: &[Seen], slot: [u8; 32]) -> Vec<Kind> {
    let at_slot = leaves.iter().filter(|(_, at, _)| *at == slot);
    at_slot
        .filter_map(|(_, _, leaf)| leaf.as_ref().map(|leaf| leaf.kind))
        .collect()
}
