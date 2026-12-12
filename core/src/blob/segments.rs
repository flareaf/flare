//! Progressive commitments: one SHA-256 per group of 16 sealed records over
//! the exact ciphertext of a blob stream, and the per-group checks that open
//! a verified prefix before the whole digest can be checked
//! (docs/guidelines/envelopes.md E1, E12; contracts/blob_stream.json;
//! docs/guidelines/delivery.md D11).

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use super::BlobError;
use super::crypto::Opener;
use super::padme::{CHUNK, LENGTH, SEALED_CHUNK, STREAM_NONCE, TAG, chunks, sealed_len};

/// Sealed records per committed group.
pub const GROUP_RECORDS: u64 = 16;
/// Ciphertext bytes in every group but the last; group 0 also holds the
/// 16-byte stream nonce in front of its records.
pub const GROUP_BYTES: u64 = GROUP_RECORDS * SEALED_CHUNK as u64;
/// The largest stream a pointer may commit to (the media cap).
pub const MAX_STREAM: u64 = crate::media::MAX_SEALED;
const MIN_STREAM: u64 = (STREAM_NONCE + TAG + LENGTH) as u64;
const HASH: usize = 32;

/// The size of the final sealed record, when `total` is a stream length a
/// sealer can produce: its last record holds a byte besides its tag.
fn final_record(total: u64) -> Option<usize> {
    if !(MIN_STREAM..=MAX_STREAM).contains(&total) {
        return None;
    }
    let size = total - STREAM_NONCE as u64 - (chunks(total) - 1) * SEALED_CHUNK as u64;
    (size > TAG as u64 && size <= SEALED_CHUNK as u64).then_some(size as usize)
}

/// How many groups a stream of `total` bytes has; zero for no valid stream.
pub fn group_count(total: u64) -> u64 {
    match final_record(total) {
        Some(_) => chunks(total).div_ceil(GROUP_RECORDS),
        None => 0,
    }
}

/// Group `group`'s ciphertext bytes, `start..end`: group 0 starts at the
/// stream nonce, every later one at a record boundary; none is empty.
pub fn group_range(total: u64, group: u64) -> Option<(u64, u64)> {
    if group >= group_count(total) {
        return None;
    }
    let start = match group {
        0 => 0,
        _ => STREAM_NONCE as u64 + group * GROUP_BYTES,
    };
    let end = total.min(STREAM_NONCE as u64 + (group + 1) * GROUP_BYTES);
    Some((start, end))
}

/// Hashes a stream's ciphertext as it is written, one commitment per group.
pub struct Committer {
    total: u64,
    at: u64,
    boundary: u64,
    hash: Sha256,
    out: Vec<u8>,
    failed: bool,
}

impl Committer {
    pub fn new(total: u64) -> Option<Self> {
        let (_, boundary) = group_range(total, 0)?;
        Some(Self {
            total,
            at: 0,
            boundary,
            hash: Sha256::new(),
            out: Vec::with_capacity(group_count(total) as usize * HASH),
            failed: false,
        })
    }

    pub fn update(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() && !self.failed {
            let room = (self.boundary - self.at).min(bytes.len() as u64) as usize;
            if room == 0 {
                self.failed = true;
                return;
            }
            let (head, rest) = bytes.split_at(room);
            self.hash.update(head);
            self.at += room as u64;
            bytes = rest;
            if self.at == self.boundary {
                self.out.extend_from_slice(&self.hash.finalize_reset());
                self.boundary = self.total.min(self.boundary + GROUP_BYTES);
            }
        }
    }

    /// The commitments, only when exactly the whole stream was written.
    pub fn finish(self) -> Option<Commitments> {
        (!self.failed && self.at == self.total).then(|| Commitments {
            hashes: self.out.into_boxed_slice(),
            total: self.total,
        })
    }
}

/// One-shot commitments over a whole sealed stream.
pub fn commitments(sealed: &[u8]) -> Option<Commitments> {
    let mut committer = Committer::new(sealed.len() as u64)?;
    committer.update(sealed);
    committer.finish()
}

/// A pointer's checked commitments for a stream of `total` bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct Commitments {
    hashes: Box<[u8]>,
    total: u64,
}

impl std::fmt::Debug for Commitments {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Commitments")
            .field("groups", &self.count())
            .finish_non_exhaustive()
    }
}

impl Commitments {
    /// The wire form, checked before anything is decoded: the exact group
    /// count for `total`, the exact encoded and decoded lengths.
    pub fn decode(text: &str, total: u64) -> Option<Self> {
        let length = usize::try_from(group_count(total))
            .ok()?
            .checked_mul(HASH)?;
        if length == 0 || text.len() != (length * 4).div_ceil(3) {
            return None;
        }
        let mut hashes = vec![0; length];
        (URL_SAFE_NO_PAD.decode_slice(text, &mut hashes).ok()? == length)
            .then(|| Self::from_stored(hashes, total))
            .flatten()
    }

    /// Commitments as the store keeps them.
    pub fn from_stored(hashes: Vec<u8>, total: u64) -> Option<Self> {
        let count = usize::try_from(group_count(total)).ok()?;
        (count != 0 && hashes.len() == count * HASH).then(|| Self {
            hashes: hashes.into_boxed_slice(),
            total,
        })
    }

    pub fn encode(&self) -> String {
        URL_SAFE_NO_PAD.encode(&self.hashes)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.hashes
    }

    pub fn count(&self) -> u64 {
        (self.hashes.len() / HASH) as u64
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    /// Whether `bytes` are exactly group `group`'s committed ciphertext.
    pub fn matches(&self, group: u64, bytes: &[u8]) -> bool {
        let Some((start, end)) = group_range(self.total, group) else {
            return false;
        };
        let at = group as usize * HASH;
        let Some(want) = self.hashes.get(at..at + HASH) else {
            return false;
        };
        bytes.len() as u64 == end - start && bool::from(Sha256::digest(bytes).ct_eq(want))
    }
}

/// Opens committed groups of one stream whose first group was checked.
pub struct Stream {
    opener: Opener,
    commitments: Commitments,
    plain_len: u64,
    count: u64,
    last: usize,
}

impl Stream {
    /// Check group 0 against its commitment, take the stream nonce from it
    /// and open its records, handing `visit` each run of file bytes with its
    /// offset in the file.
    pub fn first(
        key: &[u8; 32],
        commitments: Commitments,
        plain_len: u64,
        group0: &[u8],
        visit: impl FnMut(u64, &[u8]) -> Result<(), BlobError>,
    ) -> Result<Self, BlobError> {
        let total = commitments.total;
        let last = final_record(total).ok_or(BlobError::Tampered)?;
        if sealed_len(plain_len) != total || !commitments.matches(0, group0) {
            return Err(BlobError::Tampered);
        }
        let (nonce, records) = group0.split_at(STREAM_NONCE);
        let nonce: [u8; STREAM_NONCE] = nonce.try_into().map_err(|_| BlobError::Tampered)?;
        let stream = Self {
            opener: Opener::new(key, nonce),
            commitments,
            plain_len,
            count: chunks(total),
            last,
        };
        stream.open(0, records, visit)?;
        Ok(stream)
    }

    pub fn commitments(&self) -> &Commitments {
        &self.commitments
    }

    pub fn plain_len(&self) -> u64 {
        self.plain_len
    }

    /// Check group `group` (any, the first included) against its
    /// commitment and open every record in it.
    pub fn group(
        &self,
        group: u64,
        bytes: &[u8],
        visit: impl FnMut(u64, &[u8]) -> Result<(), BlobError>,
    ) -> Result<(), BlobError> {
        if !self.commitments.matches(group, bytes) {
            return Err(BlobError::Tampered);
        }
        let records = if group == 0 {
            bytes.get(STREAM_NONCE..).ok_or(BlobError::Tampered)?
        } else {
            bytes
        };
        self.open(group * GROUP_RECORDS, records, visit)
    }

    /// Open whole records from `first` on: each tag with its global index
    /// and final flag, record 0's length against the pointer's, and zero
    /// padding after the file.
    fn open(
        &self,
        first: u64,
        sealed: &[u8],
        mut visit: impl FnMut(u64, &[u8]) -> Result<(), BlobError>,
    ) -> Result<(), BlobError> {
        let mut buffer = Zeroizing::new(Vec::with_capacity(SEALED_CHUNK));
        let file_end = LENGTH as u64 + self.plain_len;
        let (mut at, mut index) = (0, first);
        while at < sealed.len() {
            let last = index + 1 == self.count;
            if index >= self.count {
                return Err(BlobError::Tampered);
            }
            let size = if last { self.last } else { SEALED_CHUNK };
            let record = sealed.get(at..at + size).ok_or(BlobError::Tampered)?;
            buffer.clear();
            buffer.extend_from_slice(record);
            let (plain, tag) = buffer.split_at_mut(size - TAG);
            self.opener.decrypt(index, last, plain, tag)?;
            let (mut offset, mut data) = (index * CHUNK as u64, &plain[..]);
            if index == 0 {
                let (length, rest) = plain.split_at(LENGTH.min(plain.len()));
                let length: [u8; LENGTH] = length.try_into().map_err(|_| BlobError::Tampered)?;
                if u64::from_be_bytes(length) != self.plain_len {
                    return Err(BlobError::Tampered);
                }
                (offset, data) = (LENGTH as u64, rest);
            }
            let take = file_end.saturating_sub(offset).min(data.len() as u64) as usize;
            let (file, padding) = data.split_at(take);
            if padding.iter().any(|&byte| byte != 0) {
                return Err(BlobError::Tampered);
            }
            if !file.is_empty() {
                visit(offset - LENGTH as u64, file)?;
            }
            at += size;
            index += 1;
        }
        Ok(())
    }
}

/// The first record of the file byte `offset` (records hold the length
/// prefix in front of the file).
pub fn record_of(offset: u64) -> u64 {
    (LENGTH as u64 + offset) / CHUNK as u64
}

/// The group holding record `record`.
pub fn group_of(record: u64) -> u64 {
    record / GROUP_RECORDS
}

#[cfg(test)]
mod tests;
