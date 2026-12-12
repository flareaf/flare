//! RFC 6962 Merkle tree over leaf hashes (docs/guidelines/keys.md K5, K6):
//! the tree hash, the audit path and the consistency proof of RFC 6962
//! §2.1, and their checks as RFC 9162 §2.1.3.2 and §2.1.4.2 give them.
//! Every proof is built from the hashes of complete subtrees, which a caller
//! reads from wherever it keeps them: the store keeps each one (log_nodes),
//! so a root or a proof reads O(log² n) of them; a slice of leaves hashes
//! them on demand. No storage and no clock here.

use crate::auth::tokens::sha256;

/// A leaf or node hash.
pub type Hash = [u8; 32];

/// A leaf's hash: `SHA-256(0x00 | data)`.
pub fn leaf_hash(data: &[u8]) -> Hash {
    let mut prefixed = Vec::with_capacity(data.len() + 1);
    prefixed.push(0);
    prefixed.extend_from_slice(data);
    sha256(&prefixed)
}

/// A node's hash: `SHA-256(0x01 | left | right)`.
pub fn node(left: &Hash, right: &Hash) -> Hash {
    let mut joined = [0u8; 65];
    joined[0] = 1;
    joined[1..33].copy_from_slice(left);
    joined[33..].copy_from_slice(right);
    sha256(&joined)
}

/// Where the hashes of complete subtrees come from.
pub trait Subtrees {
    type Error;
    /// The hash of the `2^level` leaves from leaf `index << level` on: a
    /// leaf's own hash at level 0.
    fn subtree(&mut self, level: u32, index: u64) -> Result<Hash, Self::Error>;
}

/// Leaves held in memory, each subtree hashed from them when asked for.
struct Leaves<'a>(&'a [Hash]);

impl Subtrees for Leaves<'_> {
    type Error = ();

    fn subtree(&mut self, level: u32, index: u64) -> Result<Hash, ()> {
        let width = 1usize.checked_shl(level).ok_or(())?;
        let start = usize::try_from(index).map_err(|_| ())?;
        let start = start.checked_mul(width).ok_or(())?;
        let end = start.checked_add(width).ok_or(())?;
        let mut layer = self.0.get(start..end).ok_or(())?.to_vec();
        while layer.len() > 1 {
            layer = layer
                .chunks(2)
                .map(|pair| match pair {
                    [left, right] => node(left, right),
                    _ => pair.first().copied().unwrap_or_default(),
                })
                .collect();
        }
        layer.first().copied().ok_or(())
    }
}

/// The largest power of two below `n`, for `n` of 2 or more.
fn split(n: u64) -> u64 {
    (n - 1).checked_ilog2().map_or(1, |bits| 1 << bits)
}

/// The tree hash of leaves `start..end`. RFC 6962 only ever asks for
/// ranges whose left part is a complete subtree, so this reads one subtree
/// per level of the right edge.
fn range_root<S: Subtrees>(nodes: &mut S, start: u64, end: u64) -> Result<Hash, S::Error> {
    let n = end - start;
    if n == 0 {
        return Ok(sha256(&[]));
    }
    if n.is_power_of_two() && start.is_multiple_of(n) {
        return nodes.subtree(n.trailing_zeros(), start / n);
    }
    let k = split(n);
    let left = range_root(nodes, start, start + k)?;
    let right = range_root(nodes, start + k, end)?;
    Ok(node(&left, &right))
}

/// The tree hash of the first `size` leaves.
pub fn root_of<S: Subtrees>(nodes: &mut S, size: u64) -> Result<Hash, S::Error> {
    range_root(nodes, 0, size)
}

/// The audit path of leaf `index` in the tree of `size` leaves, from its
/// sibling up to the root: `None` when there is no such leaf.
pub fn inclusion_of<S: Subtrees>(
    nodes: &mut S,
    index: u64,
    size: u64,
) -> Result<Option<Vec<Hash>>, S::Error> {
    if index >= size {
        return Ok(None);
    }
    let (mut start, mut end, mut path) = (0, size, Vec::new());
    while end - start > 1 {
        let k = split(end - start);
        if index < start + k {
            path.push(range_root(nodes, start + k, end)?);
            end = start + k;
        } else {
            path.push(range_root(nodes, start, start + k)?);
            start += k;
        }
    }
    path.reverse();
    Ok(Some(path))
}

/// The proof that the tree of the first `first` leaves is a prefix of the
/// tree of `size`: RFC 6962's SUBPROOF, walked from the root down. Empty
/// when `first` is 0 or `size`; `None` when `first` is past `size`.
pub fn consistency_of<S: Subtrees>(
    nodes: &mut S,
    first: u64,
    size: u64,
) -> Result<Option<Vec<Hash>>, S::Error> {
    if first > size {
        return Ok(None);
    }
    let mut proof = Vec::new();
    if first == 0 || first == size {
        return Ok(Some(proof));
    }
    let (mut start, mut end, mut m, mut whole) = (0, size, first, true);
    loop {
        if m == end - start {
            if !whole {
                proof.push(range_root(nodes, start, end)?);
            }
            break;
        }
        let k = split(end - start);
        if m <= k {
            proof.push(range_root(nodes, start + k, end)?);
            end = start + k;
        } else {
            proof.push(range_root(nodes, start, start + k)?);
            (start, m, whole) = (start + k, m - k, false);
        }
    }
    proof.reverse();
    Ok(Some(proof))
}

fn count(leaves: &[Hash]) -> u64 {
    u64::try_from(leaves.len()).unwrap_or(u64::MAX)
}

/// The tree hash of `leaves`. An empty tree's is `SHA-256("")`.
pub fn root(leaves: &[Hash]) -> Hash {
    root_of(&mut Leaves(leaves), count(leaves)).unwrap_or_else(|()| sha256(&[]))
}

/// The audit path of leaf `index`, from its sibling up to the root.
pub fn inclusion(index: usize, leaves: &[Hash]) -> Option<Vec<Hash>> {
    let index = u64::try_from(index).ok()?;
    inclusion_of(&mut Leaves(leaves), index, count(leaves)).ok()?
}

/// The proof that the tree of the first `first` leaves is a prefix of the
/// tree of all of them. Empty when `first` is 0 or all of them.
pub fn consistency(first: usize, leaves: &[Hash]) -> Option<Vec<Hash>> {
    let first = u64::try_from(first).ok()?;
    consistency_of(&mut Leaves(leaves), first, count(leaves)).ok()?
}

/// Whether `path` proves `leaf` is at `index` in the tree of `size` leaves
/// whose hash is `root`.
pub fn verify_inclusion(index: u64, size: u64, leaf: &Hash, path: &[Hash], root: &Hash) -> bool {
    if index >= size {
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

/// Whether `proof` shows the tree of `first` leaves, with the hash
/// `first_root`, is a prefix of the tree of `second`, with `second_root`.
/// From an empty tree, or to a tree of the same size, the proof is empty
/// and the roots alone decide; RFC 9162 §2.1.4.2 leaves both cases to the
/// caller.
pub fn verify_consistency(
    first: u64,
    second: u64,
    first_root: &Hash,
    second_root: &Hash,
    proof: &[Hash],
) -> bool {
    if first > second {
        return false;
    }
    if first == 0 {
        let empty = sha256(&[]);
        return proof.is_empty() && *first_root == empty && (second > 0 || *second_root == empty);
    }
    if first == second {
        return proof.is_empty() && first_root == second_root;
    }
    // The first tree's hash heads the proof when that tree is a whole
    // subtree of the second.
    let mut proof = proof.iter();
    let start = if first.is_power_of_two() {
        first_root
    } else {
        match proof.next() {
            Some(start) => start,
            None => return false,
        }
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
