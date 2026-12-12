//! RFC 6962 tree hashes and frontier arithmetic, with proof checks from
//! RFC 9162 §2.1.3.2 and §2.1.4.2 (docs/guidelines/keys.md K5, K6).

use sha2::{Digest, Sha256};

use crate::codec::sha256;

pub(super) type Hash = [u8; 32];

pub(super) const MAX_INCLUSION: usize = u64::BITS as usize;
// A consistency path can also carry the root of the starting subtree.
pub(super) const MAX_CONSISTENCY: usize = MAX_INCLUSION + 1;

pub(super) fn leaf_hash(data: &[u8]) -> Hash {
    Sha256::new()
        .chain_update([0])
        .chain_update(data)
        .finalize()
        .into()
}

fn node(left: &Hash, right: &Hash) -> Hash {
    Sha256::new()
        .chain_update([1])
        .chain_update(left)
        .chain_update(right)
        .finalize()
        .into()
}

/// Append a leaf to the complete subtrees of the first `size` leaves,
/// ordered largest to smallest, like carrying a bit in the size.
pub(super) fn append(size: u64, frontier: &mut Vec<Hash>, mut leaf: Hash) -> Option<()> {
    if size == u64::MAX || frontier.len() != size.count_ones() as usize {
        return None;
    }
    for _ in 0..size.trailing_ones() {
        leaf = node(&frontier.pop()?, &leaf);
    }
    frontier.push(leaf);
    Some(())
}

pub(super) fn root(frontier: &[Hash]) -> Hash {
    frontier
        .iter()
        .rev()
        .copied()
        .reduce(|right, left| node(&left, &right))
        .unwrap_or_else(|| sha256(&[]))
}

pub(super) fn verify_inclusion(
    index: u64,
    size: u64,
    leaf: &Hash,
    path: &[Hash],
    root: &Hash,
) -> bool {
    if index >= size || path.len() > MAX_INCLUSION {
        return false;
    }
    let (mut at, mut last, mut hash) = (index, size - 1, *leaf);
    for sibling in path {
        if last == 0 {
            return false;
        }
        if at & 1 == 1 || at == last {
            hash = node(sibling, &hash);
            while at & 1 == 0 && at != 0 {
                (at, last) = (at >> 1, last >> 1);
            }
        } else {
            hash = node(&hash, sibling);
        }
        (at, last) = (at >> 1, last >> 1);
    }
    last == 0 && hash == *root
}

pub(super) fn verify_consistency(
    first: u64,
    second: u64,
    first_root: &Hash,
    second_root: &Hash,
    proof: &[Hash],
) -> bool {
    if first > second || proof.len() > MAX_CONSISTENCY {
        return false;
    }
    if first == second {
        return proof.is_empty()
            && first_root == second_root
            && (first != 0 || *first_root == sha256(&[]));
    }
    if first == 0 {
        return proof.is_empty() && *first_root == sha256(&[]);
    }
    let mut proof = proof.iter();
    let start = if first.is_power_of_two() {
        first_root
    } else if let Some(start) = proof.next() {
        start
    } else {
        return false;
    };
    let (mut at, mut last) = (first - 1, second - 1);
    while at & 1 == 1 {
        (at, last) = (at >> 1, last >> 1);
    }
    let (mut old, mut new) = (*start, *start);
    for sibling in proof {
        if last == 0 {
            return false;
        }
        if at & 1 == 1 || at == last {
            old = node(sibling, &old);
            new = node(sibling, &new);
            while at & 1 == 0 && at != 0 {
                (at, last) = (at >> 1, last >> 1);
            }
        } else {
            new = node(&new, sibling);
        }
        (at, last) = (at >> 1, last >> 1);
    }
    last == 0 && old == *first_root && new == *second_root
}
