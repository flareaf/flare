//! Real sealed streams through the native playback and Save paths
//! (frontend roadmap decision 34; docs/guidelines/envelopes.md E2).

use std::fs;

use super::*;
use crate::blob::crypto::seal_bytes;

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

fn cached(
    plain: &[u8],
    row_plain_len: u64,
    adjust: impl FnOnce(&mut Vec<u8>),
) -> Result<(tempfile::TempDir, MediaSource), BlobError> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("media.sealed");
    let (sealed, mut ciphertext) = seal_bytes(plain)?;
    adjust(&mut ciphertext);
    fs::write(&path, ciphertext)?;
    let source = MediaSource::new(MediaSourceFields {
        name: Some("test.bin".into()),
        media_type: "application/octet-stream".into(),
        plain_len: row_plain_len,
        sealed_len: sealed.sealed_len,
        path,
        key: Zeroizing::new(sealed.key),
        stamp: "test".into(),
    });
    Ok((dir, source))
}

#[test]
fn range_and_streaming_save_exclude_length_and_padding() -> Result<(), BlobError> {
    let plain = pattern(150_000);
    let len = plain.len();
    let (_dir, source) = cached(&plain, len as u64, |_| {})?;
    assert_eq!(source.read_range(0, len as u64 - 1)?, plain);
    assert_eq!(source.read_range(65_520, 65_560)?, plain[65_520..=65_560]);
    assert_eq!(
        source.read_range(len as u64 - 16, len as u64 - 1)?,
        plain[len - 16..]
    );
    assert_eq!(
        source.read_range(len as u64 - 1, len as u64 - 1)?,
        plain[len - 1..]
    );
    let mut saved = Vec::new();
    source.copy_plain(&mut saved)?;
    assert_eq!(saved, plain);
    Ok(())
}

#[test]
fn late_range_rejects_a_different_authenticated_length_in_the_same_bucket() -> Result<(), BlobError>
{
    let plain = pattern(150_000);
    let (_dir, source) = cached(&plain, 150_001, |_| {})?;
    assert_eq!(
        source.read_range(140_000, 140_010),
        Err(BlobError::Tampered)
    );
    let mut saved = Vec::new();
    assert_eq!(source.copy_plain(&mut saved), Err(BlobError::Tampered));
    assert!(saved.is_empty());
    Ok(())
}

#[test]
fn late_range_rejects_corrupt_nonce_or_first_tag() -> Result<(), BlobError> {
    let plain = pattern(150_000);
    for offset in [0, STREAM_NONCE + SEALED_CHUNK - 1] {
        let (_dir, source) = cached(&plain, plain.len() as u64, |data| data[offset] ^= 1)?;
        assert_eq!(
            source.read_range(140_000, 140_010),
            Err(BlobError::Tampered)
        );
        let mut saved = Vec::new();
        assert_eq!(source.copy_plain(&mut saved), Err(BlobError::Tampered));
        assert!(saved.is_empty());
    }
    Ok(())
}

#[test]
fn a_tampered_chunk_is_never_released() -> Result<(), BlobError> {
    let plain = pattern(150_000);
    let (_dir, source) = cached(&plain, plain.len() as u64, |data| {
        data[STREAM_NONCE + 2 * SEALED_CHUNK - 1] ^= 1;
    })?;
    assert_eq!(source.read_range(65_520, 65_560), Err(BlobError::Tampered));
    let mut saved = Vec::new();
    assert_eq!(source.copy_plain(&mut saved), Err(BlobError::Tampered));
    assert_eq!(saved, plain[..65_528]);
    Ok(())
}

#[test]
fn rejects_extra_or_missing_sealed_bytes_before_releasing_plaintext() -> Result<(), BlobError> {
    let plain = pattern(150_000);
    for append in [false, true] {
        let (_dir, source) = cached(&plain, plain.len() as u64, |data| {
            if append {
                data.push(0);
            } else {
                data.truncate(data.len() - 1);
            }
        })?;
        assert_eq!(source.read_range(0, 0), Err(BlobError::Tampered));
        let mut saved = Vec::new();
        assert_eq!(source.copy_plain(&mut saved), Err(BlobError::Tampered));
        assert!(saved.is_empty());
    }
    Ok(())
}

#[test]
fn an_empty_save_still_checks_the_ciphertext() -> Result<(), BlobError> {
    let (_dir, source) = cached(&[], 0, |_| {})?;
    let mut saved = Vec::new();
    source.copy_plain(&mut saved)?;
    assert!(saved.is_empty());
    assert_eq!(source.read_range(0, 0), Err(BlobError::Tampered));
    let (_dir, corrupt) = cached(&[], 0, |data| data[STREAM_NONCE] ^= 1)?;
    assert_eq!(corrupt.copy_plain(&mut saved), Err(BlobError::Tampered));
    Ok(())
}
