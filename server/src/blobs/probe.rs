//! The monitor's blob check (docs/guidelines/observability.md O5, O6): a
//! read of an id that is never written, which a working blob store answers
//! "not found", and the free space an upload must leave
//! (docs/guidelines/delivery.md D12). It may leave the cell, so it is
//! bounded in time, made by one caller at a time, and its answer kept for
//! ten seconds, whoever hangs up. Nothing is created by it.

use std::time::Duration;

use tokio::sync::Mutex;

use super::backend::BlobError;
use crate::address::BlobId;
use crate::service::mailbox::uninterrupted;
use crate::state::AppState;

/// How long the backend may take to answer the probe: inside the 3
/// seconds the cell's container health check waits for the monitor.
pub const HEALTH_WITHIN: Duration = Duration::from_secs(2);
/// How long a probe's answer is kept, in seconds of the cell's clock.
pub const PROBE_KEPT_SECS: i64 = 10;
/// The local part of the id the probe reads: well formed, and never given
/// to an upload, whose ids are random.
const NEVER_WRITTEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaa";

/// The last probe's answer, behind the lock one probe holds while it runs.
#[derive(Default)]
pub struct BlobProbe(Mutex<Option<Probed>>);

struct Probed {
    /// Unix seconds of the cell's clock.
    at: i64,
    healthy: bool,
}

/// Whether the blob store works: from a kept answer under ten seconds old,
/// or from a new probe. A second caller waits for the first one's answer,
/// and a caller that hangs up leaves the probe to finish and be kept.
pub async fn healthy(app: &AppState) -> bool {
    let app = app.clone();
    let checked = uninterrupted(async move {
        let mut kept = app.blob_probe.0.lock().await;
        let now = app.clock.unix();
        if let Some(probed) = kept.as_ref()
            && (0..PROBE_KEPT_SECS).contains(&(now - probed.at))
        {
            return Ok(probed.healthy);
        }
        let healthy = probe(&app).await;
        *kept = Some(Probed { at: now, healthy });
        Ok(healthy)
    });
    checked.await.unwrap_or(false)
}

/// One read of the id nobody writes, then the free-space floor. Why it
/// failed is logged here, once for each probe; never the error's text.
async fn probe(app: &AppState) -> bool {
    if !read_probe(app).await {
        return false;
    }
    if !super::has_room(&app.config, 0, 0) {
        tracing::error!(code = "blob_room", "blob check");
        return false;
    }
    true
}

async fn read_probe(app: &AppState) -> bool {
    let id = format!("{NEVER_WRITTEN}@{}", app.config.cell_host);
    let Ok(id) = id.parse::<BlobId>() else {
        tracing::error!(code = "blob_probe_io", "blob check");
        return false;
    };
    let answered = tokio::time::timeout(HEALTH_WITHIN, app.blobs.get_range(&id, 0, 1)).await;
    let code = match answered {
        Ok(Err(BlobError::NotFound)) => return true,
        Ok(Err(BlobError::Provider(status))) => {
            tracing::error!(code = "blob_probe", status, "blob check");
            return false;
        }
        Ok(Err(BlobError::Io(_))) => "blob_probe_io",
        Ok(Ok(_)) => "blob_probe_found",
        Err(_) => "blob_probe_timeout",
    };
    tracing::error!(code, "blob check");
    false
}
