//! Optional snapshot I/O never delays the cell (docs/guidelines/observability.md O5–O6).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::{DeliveryMetrics, directory::Directory};
use crate::{config::MetricsTier, state::Closing};

const EVERY: Duration = Duration::from_secs(30);
const FLUSH_GRACE: Duration = Duration::from_secs(1);

impl DeliveryMetrics {
    pub(crate) fn spawn(
        self: &Arc<Self>,
        path: PathBuf,
        tier: MetricsTier,
        cell: String,
        closing: Closing,
    ) -> Option<JoinHandle<()>> {
        if !self.begin() {
            return None;
        }
        let metrics = Arc::clone(self);
        Some(tokio::spawn(async move {
            let io_closing = closing.clone();
            supervise_io(closing, move |cancelled| {
                run(&metrics, &path, tier, &cell, &io_closing, cancelled)
            })
            .await;
        }))
    }

    fn shutdown_work(&self, io_available: bool) -> (bool, bool) {
        let mut guard = self.lock();
        let Some(timeline) = guard.as_mut() else {
            return (false, false);
        };
        let ready = io_available && (!timeline.withheld.is_empty() || timeline.ready().is_some());
        timeline.waiting = timeline.committing.is_some();
        (ready, timeline.waiting)
    }
}

fn run(
    metrics: &DeliveryMetrics,
    path: &Path,
    tier: MetricsTier,
    cell: &str,
    closing: &Closing,
    cancelled: &AtomicBool,
) {
    let _ = metrics.worker.set(thread::current());
    let mut directory = None;
    let mut failed = false;
    while !cancelled.load(Ordering::Acquire) {
        let done = closing.is_begun();
        if done {
            metrics.finish();
        }
        metrics.tick();
        let result = (|| {
            let directory = if let Some(directory) = &mut directory {
                directory
            } else {
                directory.insert(Directory::open(path, tier, cell)?)
            };
            directory.flush(metrics, cancelled)
        })();
        if result.is_err() {
            metrics.unavailable();
            if !failed && !cancelled.load(Ordering::Acquire) {
                tracing::warn!("delivery metrics directory unavailable");
            }
        }
        failed = result.is_err();
        if done {
            let (ready, waiting) = metrics.shutdown_work(!failed);
            if ready {
                continue;
            }
            if !waiting {
                if !failed
                    && let Some(directory) = &mut directory
                    && directory.finish(cancelled).is_err()
                    && !cancelled.load(Ordering::Acquire)
                {
                    tracing::warn!("delivery metrics shutdown fence remains unclean");
                }
                break;
            }
        }
        thread::park_timeout(EVERY);
    }
}

struct IoThread {
    cancelled: Arc<AtomicBool>,
    thread: thread::Thread,
}

impl Drop for IoThread {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.thread.unpark();
    }
}

/// Tokio waits for its blocking pool when the runtime drops. Isolate the
/// optional private filesystem on a thread whose join is not required.
async fn supervise_io(closing: Closing, work: impl FnOnce(&AtomicBool) + Send + 'static) {
    let cancelled = Arc::new(AtomicBool::new(false));
    let io_cancelled = Arc::clone(&cancelled);
    let (done, mut finished) = oneshot::channel();
    let handle = thread::Builder::new()
        .name("delivery-metrics".to_owned())
        .spawn(move || {
            work(&io_cancelled);
            let _ = done.send(());
        });
    let Ok(handle) = handle else {
        tracing::warn!("delivery metrics worker unavailable");
        return;
    };
    let io = IoThread {
        cancelled,
        thread: handle.thread().clone(),
    };
    let result = tokio::select! {
        result = &mut finished => Ok(result),
        () = closing.begun() => {
            io.thread.unpark();
            tokio::time::timeout(FLUSH_GRACE, finished).await
        }
    };
    match result {
        Ok(Ok(())) => {}
        Ok(Err(_)) => tracing::warn!("delivery metrics worker stopped"),
        Err(_) => tracing::warn!("delivery metrics flush timed out"),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use serde_json::{Value, json};
    use time::{Duration as Elapsed, OffsetDateTime};

    use super::*;
    use crate::delivery_metrics::{DeliveryCount, SETTLE, directory::STATE};
    use crate::state::Clock;

    const LIMIT: Duration = Duration::from_secs(3);

    async fn until(condition: impl Fn() -> bool) {
        tokio::time::timeout(LIMIT, async {
            while !condition() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn a_stable_day_after_a_large_step_publishes_and_a_later_rollback_corrects_it() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("snapshots");
        let start = OffsetDateTime::UNIX_EPOCH;
        let clock = Clock::fixed(start - Elapsed::SECOND);
        let metrics = DeliveryMetrics::new(clock.clone());
        assert!(metrics.begin());
        let mut directory = Directory::open(&path, MetricsTier::Local, "cell.test").unwrap();
        let running = AtomicBool::new(false);
        directory.flush(&metrics, &running).unwrap();
        let jumped = start + Elapsed::days(800);
        clock.set(jumped);
        directory.flush(&metrics, &running).unwrap();
        assert!(
            !path
                .join(format!("delivery-{}.withheld.json", jumped.date()))
                .exists()
        );
        clock.advance(Elapsed::DAY);
        directory.flush(&metrics, &running).unwrap();
        clock.advance(Elapsed::DAY + SETTLE);
        directory.flush(&metrics, &running).unwrap();
        let day = (jumped + Elapsed::DAY).date();
        let count = path.join(format!("delivery-{day}.json"));
        let original = std::fs::read(&count).unwrap();

        clock.set(start);
        directory.flush(&metrics, &running).unwrap();
        assert_eq!(std::fs::read(&count).unwrap(), original);
        assert!(path.join(format!("delivery-{day}.withheld.json")).is_file());
        assert!(std::fs::read_dir(&path).unwrap().count() < 10);

        for _ in 0..5 {
            clock.advance(Elapsed::DAY);
            directory.flush(&metrics, &running).unwrap();
        }
        clock.advance(SETTLE);
        directory.flush(&metrics, &running).unwrap();
        assert!(path.join("delivery-1970-01-05.json").is_file());
    }

    #[test]
    fn dirty_restart_corrects_a_rollback_not_yet_in_the_marker_journal() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("snapshots");
        let start = OffsetDateTime::UNIX_EPOCH;
        let clock = Clock::fixed(start - Elapsed::SECOND);
        let metrics = DeliveryMetrics::new(clock.clone());
        assert!(metrics.begin());
        let mut directory = Directory::open(&path, MetricsTier::Local, "cell.test").unwrap();
        let running = AtomicBool::new(false);
        directory.flush(&metrics, &running).unwrap();
        clock.advance(Elapsed::SECOND);
        directory.flush(&metrics, &running).unwrap();
        clock.advance(Elapsed::DAY + SETTLE);
        directory.flush(&metrics, &running).unwrap();
        let count = path.join("delivery-1970-01-01.json");
        let original = std::fs::read(&count).unwrap();
        let marker = path.join("delivery-1970-01-01.withheld.json");

        clock.set(start + SETTLE);
        metrics.tick();
        assert!(!marker.exists());
        drop(directory); // No flush of the observed rollback before process loss.

        let restarted = DeliveryMetrics::new(Clock::fixed(start + Elapsed::days(2)));
        assert!(restarted.begin());
        let mut directory = Directory::open(&path, MetricsTier::Local, "cell.test").unwrap();
        directory.flush(&restarted, &running).unwrap();
        assert!(marker.is_file());
        assert_eq!(std::fs::read(count).unwrap(), original);
    }

    #[test]
    fn sub_day_retention_progress_survives_clean_daily_restarts() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("snapshots");
        let mut wall = OffsetDateTime::UNIX_EPOCH - Elapsed::SECOND;
        let count = path.join("delivery-1970-01-01.json");
        let running = AtomicBool::new(false);
        for run in 0..=34 {
            let clock = Clock::fixed(wall);
            let metrics = DeliveryMetrics::new(clock.clone());
            assert!(metrics.begin());
            let mut directory = Directory::open(&path, MetricsTier::Local, "cell.test").unwrap();
            directory.flush(&metrics, &running).unwrap();
            if run == 0 {
                clock.advance(Elapsed::SECOND);
                directory.flush(&metrics, &running).unwrap();
                clock.advance(Elapsed::DAY + SETTLE);
            } else {
                clock.advance(Elapsed::hours(23));
            }
            metrics.finish();
            directory.flush(&metrics, &running).unwrap();
            directory.finish(&running).unwrap();
            wall = clock.now() + Elapsed::hours(1);
            if run == 0 || run == 33 {
                assert!(count.is_file());
                assert!(!path.join("delivery-1970-01-01.withheld.json").exists());
            }
        }
        assert!(!count.exists());
    }

    async fn stop_with_reservation(resolve: bool) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("snapshots");
        let clock = Clock::fixed(OffsetDateTime::UNIX_EPOCH - Elapsed::SECOND);
        let metrics = Arc::new(DeliveryMetrics::new(clock.clone()));
        let closing = Closing::new();
        let worker = metrics
            .spawn(
                path.clone(),
                MetricsTier::Local,
                "cell.test".into(),
                closing.clone(),
            )
            .unwrap();
        until(|| path.join(STATE).exists()).await;
        clock.advance(Elapsed::DAY);
        let mut held = metrics.reserve(DeliveryCount::Queued, 7);
        assert!(held.is_some());
        clock.advance(Elapsed::SECOND + SETTLE);
        metrics.finish();
        closing.begin();
        until(|| metrics.lock().as_ref().unwrap().waiting).await;
        let day = path.join("delivery-1970-01-01.json");
        assert!(!day.exists());
        if resolve {
            // Closing must wake the worker promptly after the reservation rolls back.
            drop(held.take());
        } else {
            tokio::time::pause();
        }
        tokio::time::timeout(LIMIT, worker).await.unwrap().unwrap();
        let ledger: Value =
            serde_json::from_slice(&std::fs::read(path.join(STATE)).unwrap()).unwrap();
        assert_eq!(ledger["unclean"], !resolve);
        if resolve {
            let value: Value = serde_json::from_slice(&std::fs::read(day).unwrap()).unwrap();
            assert_eq!(value["counts"], json!({"queued":0,"expired":0}));
        } else {
            assert!(!day.exists());
        }
    }

    #[tokio::test]
    async fn shutdown_retries_when_an_old_reservation_rolls_back() {
        stop_with_reservation(true).await;
    }

    #[tokio::test]
    async fn shutdown_does_not_publish_a_day_with_an_unresolved_reservation() {
        stop_with_reservation(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_does_not_join_stalled_snapshot_io() {
        let closing = Closing::new();
        let (started, running) = oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let (checked, cancelled_seen) = oneshot::channel();
        let worker = tokio::spawn(supervise_io(closing.clone(), move |cancelled| {
            let _ = started.send(());
            let _ = blocked.recv();
            let _ = checked.send(cancelled.load(Ordering::Acquire));
        }));
        running.await.unwrap();
        closing.begin();
        tokio::time::timeout(2 * FLUSH_GRACE, worker)
            .await
            .unwrap()
            .unwrap();
        release.send(()).unwrap();
        assert!(cancelled_seen.await.unwrap());
    }
}
