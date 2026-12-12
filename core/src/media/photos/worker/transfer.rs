//! Fetch the normalized JPEG and schedule relay retries (delivery.md D12–D13; envelopes.md E2).

use zeroize::Zeroizing;

use super::super::jpeg;
use crate::blob::{Auth, BlobError, Sink, download};
use crate::clock::unix_seconds;
use crate::session::Net;
use crate::store::photos::Pending;

const MAX_BACKOFF: u64 = 600;

pub(super) async fn fetch_photo(
    net: &Net,
    pending: &Pending,
) -> Result<Zeroizing<Vec<u8>>, BlobError> {
    let mut bytes = Zeroizing::new(Vec::new());
    download::fetch(
        net,
        &Auth::Device,
        &pending.blob,
        Sink::Bytes(&mut bytes),
        &|_, _| {},
    )
    .await?;
    if jpeg::normalize(&mut bytes) {
        Ok(bytes)
    } else {
        Err(BlobError::Tampered)
    }
}

pub(super) fn temporary(error: &BlobError, upload: bool) -> bool {
    match error {
        BlobError::Unreachable | BlobError::Interrupted => true,
        BlobError::Gone => upload,
        BlobError::Refused { status, .. } => {
            matches!(*status, 408 | 429 | 500..=599) || (upload && matches!(*status, 401 | 409))
        }
        BlobError::Io | BlobError::Store | BlobError::Tampered => false,
    }
}

pub(super) fn now() -> i64 {
    i64::try_from(unix_seconds()).unwrap_or(i64::MAX)
}

pub(super) fn retry_at(attempts: u32, error: Option<&BlobError>) -> i64 {
    let wait = (2 << attempts.min(8)).min(MAX_BACKOFF);
    let wait = match error {
        Some(BlobError::Refused {
            retry_after: Some(seconds),
            ..
        }) => wait.max((*seconds).min(86_400)),
        _ => wait,
    };
    now().saturating_add(wait as i64)
}
