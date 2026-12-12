//! Group bounds, commitments and per-group opening (contracts/blob_stream.json;
//! docs/guidelines/envelopes.md E12).

use super::*;
use crate::blob::crypto::seal_with;

const KEY: [u8; 32] = [7; 32];

fn sealed(plain_len: usize) -> Result<(Vec<u8>, Vec<u8>), BlobError> {
    let plain: Vec<u8> = (0..plain_len).map(|at| (at % 251) as u8).collect();
    let (_, bytes) = seal_with(&KEY, &plain)?;
    Ok((plain, bytes))
}

fn groups(bytes: &[u8]) -> Vec<&[u8]> {
    let total = bytes.len() as u64;
    (0..group_count(total))
        .filter_map(|group| group_range(total, group))
        .map(|(start, end)| &bytes[start as usize..end as usize])
        .collect()
}

/// Opens every group in order and returns the file it holds.
fn open_all(
    commitments: Commitments,
    plain_len: u64,
    parts: &[&[u8]],
) -> Result<Vec<u8>, BlobError> {
    let mut file = Vec::new();
    let mut collect = |offset: u64, bytes: &[u8]| {
        assert_eq!(offset, file.len() as u64);
        file.extend_from_slice(bytes);
        Ok(())
    };
    let stream = Stream::first(&KEY, commitments, plain_len, parts[0], &mut collect)?;
    for (group, bytes) in parts.iter().enumerate().skip(1) {
        stream.group(group as u64, bytes, &mut collect)?;
    }
    Ok(file)
}

#[test]
fn groups_cover_the_stream_from_the_nonce_without_an_empty_last() {
    // Exactly 16 records after the nonce: one group, nothing after it.
    let exact = 16 + GROUP_BYTES;
    assert_eq!(group_count(exact), 1);
    assert_eq!(group_range(exact, 0), Some((0, exact)));
    assert_eq!(group_range(exact, 1), None);
    // One more record starts group 1 at the record boundary.
    let more = exact + 32;
    assert_eq!(group_count(more), 2);
    assert_eq!(group_range(more, 1), Some((exact, more)));
    // No stream a sealer cannot write, and nothing past the cap.
    assert_eq!(group_count(16 + TAG as u64), 0);
    assert_eq!(group_count(MAX_STREAM + 1), 0);
}

#[test]
fn a_verified_prefix_opens_to_the_file() -> Result<(), BlobError> {
    for plain_len in [0, 100, 16 * CHUNK - 8, 16 * CHUNK, 3_500_000] {
        let (plain, bytes) = sealed(plain_len)?;
        let commitments = commitments(&bytes).ok_or(BlobError::Tampered)?;
        let wire = commitments.encode();
        let decoded = Commitments::decode(&wire, bytes.len() as u64);
        assert_eq!(decoded.as_ref(), Some(&commitments), "{plain_len}");
        let file = open_all(commitments, plain_len as u64, &groups(&bytes))?;
        assert_eq!(file, plain, "{plain_len}");
    }
    Ok(())
}

#[test]
fn streaming_and_one_shot_commitments_agree() -> Result<(), BlobError> {
    let (_, bytes) = sealed(2_500_000)?;
    let mut committer = Committer::new(bytes.len() as u64).ok_or(BlobError::Tampered)?;
    for piece in bytes.chunks(70_001) {
        committer.update(piece);
    }
    assert_eq!(committer.finish(), commitments(&bytes));
    let mut long = Committer::new(bytes.len() as u64).ok_or(BlobError::Tampered)?;
    long.update(&bytes);
    long.update(&[0]);
    assert!(long.finish().is_none());
    Ok(())
}

#[test]
fn malformed_wire_commitments_are_no_commitments() -> Result<(), BlobError> {
    let (_, bytes) = sealed(2_500_000)?;
    let total = bytes.len() as u64;
    let wire = commitments(&bytes).ok_or(BlobError::Tampered)?.encode();
    assert!(Commitments::decode(&wire[1..], total).is_none());
    assert!(Commitments::decode(&format!("{wire}A"), total).is_none());
    assert!(Commitments::decode(&format!("{wire}="), total).is_none());
    assert!(Commitments::decode(&format!("+{}", &wire[1..]), total).is_none());
    // The same text for a stream with another group count.
    assert!(Commitments::decode(&wire, 16 + GROUP_BYTES).is_none());
    assert!(Commitments::decode("", total).is_none());
    Ok(())
}

#[test]
fn tampered_swapped_or_misattributed_groups_fail() -> Result<(), BlobError> {
    let plain_len = 3 * 16 * CHUNK;
    let (_, bytes) = sealed(plain_len)?;
    let commitments = commitments(&bytes).ok_or(BlobError::Tampered)?;
    let parts = groups(&bytes);
    assert_eq!(parts.len(), 4);
    let ok = |parts: &[&[u8]]| open_all(commitments.clone(), plain_len as u64, parts);
    let mut flipped = parts[1].to_vec();
    flipped[100] ^= 1;
    assert_eq!(
        ok(&[parts[0], &flipped, parts[2], parts[3]]),
        Err(BlobError::Tampered)
    );
    assert_eq!(
        ok(&[parts[0], parts[2], parts[1], parts[3]]),
        Err(BlobError::Tampered)
    );
    let mut nonce = parts[0].to_vec();
    nonce[0] ^= 1;
    assert_eq!(ok(&[&nonce]), Err(BlobError::Tampered));
    // The right file claimed at another length.
    let stream = Stream::first(
        &KEY,
        commitments.clone(),
        plain_len as u64 + 1,
        parts[0],
        |_, _| Ok(()),
    );
    assert!(stream.is_err());
    // A whole digest of another stream's groups cannot stand in.
    let (_, other) = sealed(plain_len)?;
    assert_eq!(ok(&groups(&other)), Err(BlobError::Tampered));
    Ok(())
}

#[test]
fn records_map_file_offsets_after_the_length() {
    assert_eq!(record_of(0), 0);
    assert_eq!(record_of(CHUNK as u64 - 9), 0);
    assert_eq!(record_of(CHUNK as u64 - 8), 1);
    assert_eq!(group_of(15), 0);
    assert_eq!(group_of(16), 1);
}
