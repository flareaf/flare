//! Read exact file bytes from a lease's verified prefix: reopen the owned
//! ciphertext, check again every group the range needs (and group 0, for
//! the nonce and the file's length) against its commitment and tags, and
//! slice only the bytes asked for (docs/guidelines/app.md F8;
//! docs/guidelines/envelopes.md E2, E12).

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

use zeroize::Zeroizing;

use crate::blob::BlobError;
use crate::blob::segments::{Commitments, Stream, group_of, group_range, record_of};

/// What a read needs from its lease; nothing here leaves native code.
pub(super) struct Source<'a> {
    pub key: &'a [u8; 32],
    pub commitments: &'a Commitments,
    pub plain_len: u64,
    /// The partial ciphertext, then its final name once promoted.
    pub part: &'a Path,
    pub sealed: &'a Path,
}

/// The sealed bytes a read of file bytes `start..=end` needs verified.
pub(super) fn needed(commitments: &Commitments, end: u64) -> Option<u64> {
    let group = group_of(record_of(end));
    group_range(commitments.total(), group).map(|(_, stop)| stop)
}

/// File bytes `start..=end`, every byte from a group checked just now.
pub(super) fn read(source: &Source<'_>, start: u64, end: u64) -> Result<Vec<u8>, BlobError> {
    if start > end || end >= source.plain_len {
        return Err(BlobError::Tampered);
    }
    let mut file = open(source)?;
    let total = source.commitments.total();
    let want = usize::try_from(end - start + 1).map_err(|_| BlobError::Tampered)?;
    let mut out = Vec::with_capacity(want);
    let mut take = |offset: u64, bytes: &[u8]| {
        let first = start.max(offset);
        let last = end.min(offset + bytes.len() as u64 - 1);
        if first <= last {
            out.extend_from_slice(&bytes[(first - offset) as usize..=(last - offset) as usize]);
        }
        Ok(())
    };
    let group0 = group(&mut file, total, 0)?;
    let stream = Stream::first(
        source.key,
        source.commitments.clone(),
        source.plain_len,
        &group0,
        &mut take,
    )?;
    let (first, last) = (group_of(record_of(start)), group_of(record_of(end)));
    for index in first.max(1)..=last {
        stream.group(index, &group(&mut file, total, index)?, &mut take)?;
    }
    if out.len() != want {
        return Err(BlobError::Tampered);
    }
    Ok(out)
}

/// The owned regular file, never a link; a part promoted while this read
/// began is found under its final name.
fn open(source: &Source<'_>) -> Result<File, BlobError> {
    for path in [source.part, source.sealed] {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => (),
            Ok(_) => return Err(BlobError::Tampered),
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
        match File::open(path) {
            Ok(file) if file.metadata()?.is_file() => return Ok(file),
            Ok(_) => return Err(BlobError::Tampered),
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(BlobError::Gone)
}

fn group(file: &mut File, total: u64, index: u64) -> Result<Zeroizing<Vec<u8>>, BlobError> {
    let (start, end) = group_range(total, index).ok_or(BlobError::Tampered)?;
    let mut bytes = Zeroizing::new(vec![0; (end - start) as usize]);
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut bytes)
        .map_err(|error| match error.kind() {
            // Fewer bytes than verified: the file changed under the lease.
            ErrorKind::UnexpectedEof => BlobError::Tampered,
            _ => BlobError::Io,
        })?;
    Ok(bytes)
}
