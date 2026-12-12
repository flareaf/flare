//! The sweeper (docs/guidelines/delivery.md D3): the one background loop.
//! Everything that expires is a named job in `JOBS`, run every hour in the
//! server process. A job that fails is logged and tried again at the next
//! turn; it never stops the jobs after it or the server.

use std::pin::Pin;
use std::time::Duration;

use time::OffsetDateTime;
use tokio::task::JoinHandle;

use crate::cells::handoff;
use crate::error::ApiResult;
use crate::service;
use crate::state::AppState;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One expiry job: given the time, it deletes what has ended and says how
/// many rows that was.
pub type Job = fn(AppState, OffsetDateTime) -> BoxFuture<'static, ApiResult<u64>>;

/// Every job, in the order a sweep runs them. A task that adds something
/// that expires adds its line here.
pub const JOBS: &[(&str, Job)] = &[
    ("mailbox_items", mailbox_items),
    ("challenges", challenges),
    ("contact_tokens", contact_tokens),
    ("key_packages", key_packages),
    ("idempotency", idempotency),
    ("groups", groups),
    ("rate_buckets", rate_buckets),
    ("link_windows", link_windows),
    ("pairings", pairings),
    ("engagements", engagements),
    ("blobs", blobs),
    ("outbox", outbox),
    ("handles_freed", handles_freed),
];

/// How long the loop waits between sweeps.
const EVERY: Duration = Duration::from_secs(3600);

fn mailbox_items(app: AppState, now: OffsetDateTime) -> BoxFuture<'static, ApiResult<u64>> {
    Box::pin(async move { service::mailbox::expire(&app, now).await })
}

/// A freed handle is held 30 days, for its last key or for nobody, and
/// then let go (docs/guidelines/keys.md K7).
fn handles_freed(app: AppState, now: OffsetDateTime) -> BoxFuture<'static, ApiResult<u64>> {
    Box::pin(async move { Ok(app.store.handles_freed_expire(now.unix_timestamp()).await?) })
}

fn challenges(app: AppState, now: OffsetDateTime) -> BoxFuture<'static, ApiResult<u64>> {
    Box::pin(async move { Ok(app.store.challenge_expire(now.unix_timestamp()).await?) })
}

fn contact_tokens(app: AppState, now: OffsetDateTime) -> BoxFuture<'static, ApiResult<u64>> {
    Box::pin(async move {
        Ok(app
            .store
            .contact_tokens_expire(now.unix_timestamp())
            .await?)
    })
}

fn key_packages(app: AppState, now: OffsetDateTime) -> BoxFuture<'static, ApiResult<u64>> {
    Box::pin(async move { service::keys::expire(&app, now).await })
}

fn idempotency(app: AppState, now: OffsetDateTime) -> BoxFuture<'static, ApiResult<u64>> {
    Box::pin(async move { service::groups::forget(&app, now).await })
}

fn groups(app: AppState, now: OffsetDateTime) -> BoxFuture<'static, ApiResult<u64>> {
    Box::pin(async move { service::groups::ended(&app, now).await })
}

fn rate_buckets(app: AppState, now: OffsetDateTime) -> BoxFuture<'static, ApiResult<u64>> {
    Box::pin(async move { Ok(app.limiter.drop_idle(now)) })
}

/// A window stays readable as `expired` for an hour after it ends (K8).
fn link_windows(app: AppState, now: OffsetDateTime) -> BoxFuture<'static, ApiResult<u64>> {
    Box::pin(async move {
        Ok(app
            .store
            .windows_expire(now.unix_timestamp() - 3600)
            .await?)
    })
}

/// An ended pairing loses its code and any token nobody read, and is
/// deleted an hour after it ends (docs/guidelines/agents.md A2).
fn pairings(app: AppState, now: OffsetDateTime) -> BoxFuture<'static, ApiResult<u64>> {
    Box::pin(async move { Ok(app.store.pairings_expire(now.unix_timestamp()).await?) })
}

/// An open engagement invite past its end closes and tells its room; a
/// closed one is deleted 30 days after it closed (docs/guidelines/keys.md
/// K13).
fn engagements(app: AppState, now: OffsetDateTime) -> BoxFuture<'static, ApiResult<u64>> {
    Box::pin(async move { service::engagements::expire(&app, now).await })
}

/// Blobs and uploads that ended lose their bytes, and a gone blob's row
/// goes 30 days later (docs/guidelines/delivery.md D13).
fn blobs(app: AppState, now: OffsetDateTime) -> BoxFuture<'static, ApiResult<u64>> {
    Box::pin(async move { service::blob_sweep::sweep(&app, now).await })
}

/// An outbox row goes once it has waited as long as a mailbox item may
/// (docs/guidelines/cells.md C10).
fn outbox(app: AppState, now: OffsetDateTime) -> BoxFuture<'static, ApiResult<u64>> {
    Box::pin(async move { handoff::expire(&app, now).await })
}

/// Runs each job once, at the clock's time, and returns every result.
pub async fn run_jobs(
    app: &AppState,
    jobs: &[(&'static str, Job)],
) -> Vec<(&'static str, ApiResult<u64>)> {
    let mut results = Vec::with_capacity(jobs.len());
    for (name, job) in jobs {
        results.push((*name, job(app.clone(), app.clock.now()).await));
    }
    results
}

/// One sweep: every job in `JOBS`.
pub async fn run_once(app: &AppState) -> Vec<(&'static str, ApiResult<u64>)> {
    run_jobs(app, JOBS).await
}

/// Starts the loop. The first sweep runs at once, which cleans up after a
/// restart. A log line names the job and a count or why it failed, nothing
/// that was deleted (D4).
pub fn spawn(app: AppState) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut turns = tokio::time::interval(EVERY);
        loop {
            turns.tick().await;
            for (job, result) in run_once(&app).await {
                match result {
                    Ok(0) => {}
                    Ok(count) => tracing::info!(job, count, "sweep"),
                    Err(error) => tracing::error!(job, ?error, "sweep failed"),
                }
            }
        }
    })
}
