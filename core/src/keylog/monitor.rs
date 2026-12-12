//! Fold settled pages before publishing any frontier or scoped observations
//! (docs/guidelines/keys.md K5, K6).

use subtle::ConstantTimeEq;

use super::leaf::{self, Leaf};
use super::tree::{self, Hash, MAX_INCLUSION};
use super::verify::{Trust, TrustedHead};
use super::{LeavesPage, LogHead, bytes};

const MAX_PAGE: usize = 1024;

#[derive(Clone, Debug)]
pub(crate) struct Kept {
    pub size: u64,
    pub frontier: Vec<Hash>,
    pub head: LogHead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Seen {
    pub index: u64,
    pub slot: Hash,
    pub kind: u8,
    pub commitment: Hash,
}

impl Seen {
    pub(crate) fn tombstone(self) -> bool {
        self.kind == leaf::TOMBSTONE
    }

    pub(crate) fn vrf_key(self) -> bool {
        self.kind == leaf::KEY
    }
}

pub(crate) enum Step {
    More,
    Complete { kept: Kept, seen: Vec<Seen> },
}

pub(crate) struct Monitor<'a> {
    trust: &'a Trust,
    slots: &'a [(Hash, u64)],
    at: u64,
    frontier: Option<Vec<Hash>>,
    // During bootstrap the prefix is signed and pinned, but not yet folded.
    pending_anchor: Option<TrustedHead>,
    latest: TrustedHead,
    seen: Vec<Seen>,
}

impl<'a> Monitor<'a> {
    pub(crate) fn new(trust: &'a Trust, kept: &Kept, slots: &'a [(Hash, u64)]) -> Option<Self> {
        let mut monitor = Self::resume(trust, &kept.head, slots)?;
        if kept.size != monitor.at
            || kept.frontier.len() != kept.size.count_ones() as usize
            || tree::root(&kept.frontier) != monitor.latest.root
        {
            return None;
        }
        monitor.frontier = Some(kept.frontier.clone());
        Some(monitor)
    }

    /// A proof accepted at a newer signed head must also agree with the
    /// checkpoint we retain. Fold through that exact root, not a sibling
    /// branch the directory can extend from the old checkpoint.
    pub(crate) fn extend(
        trust: &'a Trust,
        kept: &Kept,
        head: &LogHead,
        slots: &'a [(Hash, u64)],
        now: u64,
    ) -> Option<Self> {
        let anchor = trust.against(head, &kept.head, now)?;
        let mut monitor = Self::new(trust, kept, slots)?;
        if anchor.size > kept.size {
            monitor.pending_anchor = Some(anchor);
            monitor.latest = anchor;
        }
        Some(monitor)
    }

    /// Rebuild a frontier starting at a previously verified signed head.
    pub(crate) fn resume(
        trust: &'a Trust,
        anchor: &LogHead,
        slots: &'a [(Hash, u64)],
    ) -> Option<Self> {
        let (anchor, _) = trust.historical(anchor)?;
        Some(Self {
            trust,
            slots,
            at: anchor.size,
            frontier: None,
            pending_anchor: None,
            latest: anchor,
            seen: Vec::new(),
        })
    }

    /// Start at zero once pin has proven the first leaf of `anchor`.
    pub(crate) fn bootstrap(
        trust: &'a Trust,
        anchor: &LogHead,
        slots: &'a [(Hash, u64)],
        now: u64,
    ) -> Option<Self> {
        let anchor = trust.signed(anchor, now)?;
        Some(Self {
            trust,
            slots,
            at: 0,
            frontier: Some(Vec::new()),
            pending_anchor: Some(anchor),
            latest: anchor,
            seen: Vec::new(),
        })
    }

    pub(crate) fn at(&self) -> u64 {
        self.at
    }

    /// An incomplete candidate cannot publish anything. On refusal the
    /// caller discards it and retries from the last durable checkpoint.
    pub(crate) fn fold(&mut self, page: LeavesPage, now: u64) -> Option<Step> {
        if page.start != self.at
            || page.leaves.len() > MAX_PAGE
            || page.frontier.len() > MAX_INCLUSION
            || !page.head.consistency.is_empty()
        {
            return None;
        }
        let head = self.trust.signed(&page.head, now)?;
        let end = self.at.checked_add(page.leaves.len() as u64)?;
        if !head.not_before(self.latest) || end > head.size || (end == self.at && end < head.size) {
            return None;
        }
        let mut frontier = self.frontier(&page.frontier)?;
        let mut pending_anchor = self.pending_anchor;
        let mut relevant = Vec::new();
        for (index, text) in (self.at..end).zip(page.leaves) {
            let wire = bytes(&text)?;
            tree::append(index, &mut frontier, Leaf::hash_wire(&wire))?;
            let size = index + 1;
            if let Some(anchor) = pending_anchor.filter(|anchor| size == anchor.size) {
                if tree::root(&frontier) != anchor.root {
                    return None;
                }
                pending_anchor = None;
            }
            if size == self.latest.size && tree::root(&frontier) != self.latest.root {
                return None;
            }
            if let Some(seen) = self.relevant(index, Leaf::from_wire(&wire)?) {
                relevant.push(seen);
            }
        }
        if end == head.size && (pending_anchor.is_some() || tree::root(&frontier) != head.root) {
            return None;
        }
        self.at = end;
        self.latest = head;
        self.pending_anchor = pending_anchor;
        self.seen.extend(relevant);
        if end < head.size {
            self.frontier = Some(frontier);
            return Some(Step::More);
        }
        self.frontier = None;
        Some(Step::Complete {
            kept: Kept {
                size: end,
                frontier,
                head: page.head,
            },
            seen: std::mem::take(&mut self.seen),
        })
    }

    fn frontier(&self, served: &[String]) -> Option<Vec<Hash>> {
        if let Some(frontier) = &self.frontier {
            return Some(frontier.clone());
        }
        if self.at != self.latest.size || served.len() != self.at.count_ones() as usize {
            return None;
        }
        let frontier: Vec<Hash> = served
            .iter()
            .map(|text| bytes(text))
            .collect::<Option<_>>()?;
        (tree::root(&frontier) == self.latest.root).then_some(frontier)
    }

    fn relevant(&self, index: u64, leaf: Leaf) -> Option<Seen> {
        (index > 0
            && (leaf.kind == leaf::KEY
                || self
                    .slots
                    .iter()
                    .any(|(slot, from)| index >= *from && leaf.slot == *slot)))
        .then_some(Seen {
            index,
            slot: leaf.slot,
            kind: leaf.kind,
            commitment: leaf.commitment,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Act {
    Take,
    Free,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Report {
    pub consumed: usize,
    pub foreign: Vec<u64>,
    pub server_tombstones: Vec<u64>,
    pub foreign_keys: Vec<u64>,
}

/// Match only the next own act. A foreign leaf never consumes an act;
/// `consumed` identifies where to continue after a page or a restart.
pub(crate) fn report(
    seen: &[Seen],
    (slot, from): (Hash, u64),
    (opening, key): (&Hash, &Hash),
    acts: &[Act],
    consumed: usize,
) -> Option<Report> {
    if consumed > acts.len() {
        return None;
    }
    let binding = leaf::commitment(opening, key);
    let tombstone = leaf::tombstone_commitment(opening, key);
    let mut report = Report {
        consumed,
        ..Report::default()
    };
    let mut last = None;
    for leaf in seen {
        if last.is_some_and(|last| last >= leaf.index) {
            return None;
        }
        last = Some(leaf.index);
        if leaf.kind == leaf::KEY && leaf.index > 0 {
            report.foreign_keys.push(leaf.index);
        }
        if leaf.slot != slot || leaf.index < from || leaf.index == 0 {
            continue;
        }
        let next = acts.get(report.consumed);
        let made = &leaf.commitment;
        match leaf.kind {
            leaf::BINDING if bool::from(binding.ct_eq(made)) && next == Some(&Act::Take) => {
                report.consumed += 1;
            }
            leaf::TOMBSTONE if bool::from(tombstone.ct_eq(made)) && next == Some(&Act::Free) => {
                report.consumed += 1;
            }
            leaf::TOMBSTONE if bool::from(tombstone.ct_eq(made) | made.ct_eq(&[0; 32])) => {
                report.server_tombstones.push(leaf.index);
            }
            _ => report.foreign.push(leaf.index),
        }
    }
    Some(report)
}
