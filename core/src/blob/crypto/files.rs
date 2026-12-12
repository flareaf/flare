//! Exclusive local blob output and cleanup (docs/guidelines/envelopes.md E2).

use std::fs::{self, File, OpenOptions};
use std::path::Path;

use super::BlobError;

pub(super) fn with_new_file<T>(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<T, BlobError>,
) -> Result<T, BlobError> {
    // Exclusive creation also keeps a source alias from being truncated.
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|_| BlobError::Io)?;
    let result = write(&mut file);
    if result.is_err() {
        drop(file);
        fs::remove_file(path).map_err(|_| BlobError::Io)?;
    }
    result
}

/// Open a whole saved stream into a file the caller already holds, checking
/// its length and every chunk. A failure leaves the caller to discard what
/// was written.
pub(crate) fn open_into(
    src: &Path,
    dest: &mut impl std::io::Write,
    key: &[u8; 32],
    expected: u64,
) -> Result<(), BlobError> {
    let src = File::open(src)?;
    let total = src.metadata()?.len();
    if total != super::super::padme::sealed_len(expected) {
        return Err(BlobError::Tampered);
    }
    let plain = super::visit_plain(src, total, key, |_, chunk| {
        dest.write_all(chunk).map_err(|_| BlobError::Io)
    })?;
    dest.flush()?;
    (plain == expected).then_some(()).ok_or(BlobError::Tampered)
}
