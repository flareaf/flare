//! The mailbox's rules (docs/guidelines/delivery.md D2, D3, D5;
//! docs/guidelines/observability.md O4; ARCHITECTURE.md §5): acknowledged
//! means deleted, ciphertext nobody collects is deleted when the mailbox's
//! time to live has passed, and whoever queues an item says so through
//! `arrived`, after its transaction and in one piece with it.

use time::OffsetDateTime;
use tracing::Instrument;

use crate::api::delivery::mailbox::ItemKind;
use crate::auth::extract::Device;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

const DAY_SECS: i64 = 86_400;

/// Says that an item was queued for a mailbox, or that its stream should
/// look again: a followed stream of that mailbox reads once more, and the
/// mailbox's device is woken when no stream is open (docs/guidelines/push.md
/// P1 to P4). Call it after the transaction commits, never before. This is
/// the only caller of `app.streams.notify`, and the only caller of
/// `push::Pusher::wake` outside `push/`: every path that queues, hand-off
/// included, wakes through it. The wake is spawned in the request's span
/// (O4) and never awaited, so a slow provider delays no answer; a mailbox
/// with an open followed stream costs no task. After `remove_device_tx`
/// the device has no target, so the `arrived` that follows a removal
/// wakes nobody.
pub fn arrived(app: &AppState, mailbox_id: i64) {
    app.streams.notify(&mailbox_id);
    if app.streams.is_open(&mailbox_id) {
        return;
    }
    let app = app.clone();
    let wake = async move {
        app.push.wake(&app, mailbox_id).await;
    };
    tokio::spawn(wake.in_current_span());
}

/// Runs `work` to its end even if the request that asked for it is
/// dropped, which is what happens to a handler when its client hangs up. A
/// write and the `arrived` that follows it are one piece of work: the write
/// commits on its own thread whatever becomes of the request, so run
/// together here, or a sender on a bad connection leaves an item queued and
/// nobody told.
pub async fn uninterrupted<T, F>(work: F) -> ApiResult<T>
where
    F: Future<Output = ApiResult<T>> + Send + 'static,
    T: Send + 'static,
{
    // In the request's span, so a line it writes carries the request id.
    let done = tokio::spawn(work.in_current_span()).await;
    done.unwrap_or(Err(ApiError::Internal("a task did not finish")))
}

/// Queues one item at the clock's time and wakes the mailbox's stream.
/// Returns the item's sequence number.
pub async fn enqueue(
    app: &AppState,
    mailbox_id: i64,
    kind: ItemKind,
    group_id: Option<String>,
    ciphertext: Vec<u8>,
) -> ApiResult<u64> {
    let app = app.clone();
    uninterrupted(async move {
        let now = app.clock.unix();
        let queued = app
            .store
            .enqueue(mailbox_id, kind, group_id, ciphertext, now);
        let seq = queued.await?;
        arrived(&app, mailbox_id);
        Ok(seq)
    })
    .await
}

/// Deletes what the caller has stored: every item of its own mailbox
/// through `through`. An agent acknowledges its mailbox as a device does.
pub async fn ack(app: &AppState, caller: &Device, through: u64) -> ApiResult<()> {
    app.store.ack(caller.mailbox_id, through).await?;
    Ok(())
}

/// Deletes the items that have waited longer than `FLARE_MAILBOX_TTL_DAYS`.
/// The sweeper's `mailbox_items` job.
pub async fn expire(app: &AppState, now: OffsetDateTime) -> ApiResult<u64> {
    let kept = i64::from(app.config.mailbox_ttl_days) * DAY_SECS;
    Ok(app.store.expire(now.unix_timestamp() - kept).await?)
}
