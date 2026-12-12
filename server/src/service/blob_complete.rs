//! A blob made whole, and how long it is held (docs/guidelines/delivery.md
//! D11, D12, D13; ARCHITECTURE.md §5, §7): the
//! staging file handed to the backend and the row marked `complete`, with
//! the time it ends, relayed or kept; the places a network's pieces and
//! reads share; and the one log line of a backend call that failed.

use std::path::Path;

use crate::address::BlobId;
use crate::blobs::{BlobError, Owner};
use crate::config::BlobRetention;
use crate::error::{ApiError, ApiResult};
use crate::refusal;
use crate::service::blobs::no_upload;
use crate::state::AppState;
use crate::waiters::Place;

const DAY_SECS: i64 = 86_400;
/// How long a relayed blob waits at most for its readers: as long as
/// undelivered ciphertext waits in a mailbox (ARCHITECTURE.md §5).
pub const RELAY_SECS: i64 = 30 * DAY_SECS;
/// How long a kept blob is held.
pub const KEEP_SECS: i64 = 30 * DAY_SECS;

/// Logs a backend call that failed, once, where it is turned into an
/// answer or skipped. Never an id, a path or the error's text.
pub(crate) fn warn(code: &'static str, error: &BlobError) {
    match error {
        BlobError::Provider(status) => tracing::warn!(code, status, "blob backend"),
        _ => tracing::warn!(code, "blob backend"),
    }
}

/// Hands the whole file to the backend and marks the blob `complete`.
pub(crate) async fn complete(
    app: &AppState,
    blob_id: &BlobId,
    owner: &str,
    path: &Path,
) -> ApiResult<()> {
    if let Err(error) = app.blobs.put_file(blob_id, path).await {
        warn("blob_put", &error);
        return Err(ApiError::Unavailable(refusal::BLOB_STORE_REFUSED));
    }
    let now = app.clock.unix();
    let store = &app.store;
    let id = blob_id.clone();
    let marked = match (Owner::parse(owner), app.config.blob_retention) {
        (Some(Owner::Group(group_id)), BlobRetention::Relay) => {
            let ends = now + RELAY_SECS;
            store.blob_complete(id, ends, Some(group_id), now).await?
        }
        (Some(Owner::Group(_)), BlobRetention::Keep) => {
            store.blob_complete(id, now + KEEP_SECS, None, now).await?
        }
        (None, _) => return Err(ApiError::Internal("a blob's owner is not readable")),
    };
    if !marked {
        // The row went meanwhile: no object is left that no row names.
        if let Err(error) = app.blobs.delete(blob_id).await {
            warn("blob_delete", &error);
        }
        return Err(no_upload());
    }
    let _ = tokio::fs::remove_file(path).await;
    app.blob_pieces.notify(&blob_id.to_string());
    Ok(())
}

/// At most 64 pieces and read bodies per network.
pub(crate) fn request_place(app: &AppState, network: &str) -> ApiResult<Place<String>> {
    app.blob_requests
        .take(network.to_owned(), 64)
        .ok_or(ApiError::RateLimited {
            // A place is given back when a request ends, and nothing says when.
            refusal: refusal::TOO_MANY_BLOB_REQUESTS,
            retry_after: 1,
        })
}
