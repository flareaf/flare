//! Delivery snapshot boundaries and privacy (docs/guidelines/delivery.md D2–D5).

#![allow(clippy::unwrap_used, clippy::panic)]

use std::fs;
use std::future::{Future, poll_fn};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::task::Poll;

use serde_json::{Value, json};
use time::{Duration, Month, OffsetDateTime};
use tokio::sync::oneshot;

use super::directory::{Directory, STATE};
use super::*;
use crate::api::delivery::mailbox::ItemKind;
use crate::config::{Config, MetricsTier};
use crate::service::mailbox::enqueue;
use crate::state::AppState;
use crate::store::SqliteStore;
use crate::store::accounts::{DeviceKind, NewDeviceRow, Registered};
use crate::sweeper;

const DAY: Duration = Duration::days(1);
const SECOND: Duration = Duration::seconds(1);

fn midnight(day: u8) -> OffsetDateTime {
    Date::from_calendar_date(2026, Month::January, day)
        .unwrap()
        .midnight()
        .assume_utc()
}

fn begin(at: OffsetDateTime) -> (Clock, DeliveryMetrics) {
    let clock = Clock::fixed(at);
    let metrics = DeliveryMetrics::new(clock.clone());
    assert!(metrics.begin());
    (clock, metrics)
}

const CELL: &str = "cell.test:4181";
static RUNNING: AtomicBool = AtomicBool::new(false);

fn local(path: &Path) -> Directory<'_> {
    Directory::open(path, MetricsTier::Local, CELL).unwrap()
}

fn body(day: Date) -> String {
    format!("delivery-{day}.json")
}

fn marker(day: Date) -> String {
    format!("delivery-{day}.withheld.json")
}

fn assert_marker(path: &Path, day: Date) {
    let file = path.join(marker(day));
    let value: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(
        value,
        json!({"sourceTier":"local", "sourceCell":CELL, "windowStart":format!("{day}T00:00:00Z")})
    );
    assert_eq!(fs::metadata(file).unwrap().permissions().mode() & 0o077, 0);
}

fn boot(path: &Path) -> (Clock, DeliveryMetrics, Directory<'_>) {
    let (clock, metrics) = begin(midnight(1) - SECOND);
    let mut directory = local(path);
    directory.flush(&metrics, &RUNNING).unwrap();
    clock.advance(SECOND);
    directory.flush(&metrics, &RUNNING).unwrap();
    (clock, metrics, directory)
}

fn record(metrics: &DeliveryMetrics, count: DeliveryCount, amount: u64) {
    if let Some(reservation) = metrics.reserve(count, amount) {
        reservation.committed();
    }
}

#[test]
fn requires_a_stable_settle_interval_and_an_idle_day_is_real_zero() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("snapshots");
    let (clock, metrics, mut directory) = boot(&path);
    clock.advance(DAY + SETTLE - SECOND);
    directory.flush(&metrics, &RUNNING).unwrap();
    let day = path.join(body(midnight(1).date()));
    assert!(!day.exists());
    clock.advance(SECOND);
    directory.flush(&metrics, &RUNNING).unwrap();
    let value: Value = serde_json::from_slice(&fs::read(day).unwrap()).unwrap();
    assert_eq!(value["counts"], json!({"queued":0,"expired":0}));
    assert!(!path.join(body(midnight(2).date())).exists());
    assert!(!path.join(body((midnight(1) - DAY).date())).exists());
}

#[test]
fn wall_only_midnight_crossing_withholds_both_days_even_with_subthreshold_step() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("snapshots");
    let (clock, metrics, mut directory) = boot(&path);
    clock.advance(DAY - SECOND);
    record(&metrics, DeliveryCount::Queued, 1);
    clock.set(midnight(2));
    directory.flush(&metrics, &RUNNING).unwrap();
    clock.advance(DAY);
    directory.flush(&metrics, &RUNNING).unwrap();
    assert_marker(&path, midnight(1).date());
    for at in [midnight(1), midnight(2)] {
        assert!(!path.join(body(at.date())).exists());
    }
    assert!(!path.join(marker(midnight(2).date())).exists());
    clock.advance(DAY + SETTLE);
    directory.flush(&metrics, &RUNNING).unwrap();
    assert!(path.join(body(midnight(3).date())).exists());
}

#[test]
fn same_day_forward_step_restarts_settling_and_overflow_does_not_clip() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("snapshots");
    let (clock, metrics, mut directory) = boot(&path);
    record(&metrics, DeliveryCount::Expired, MAX_COUNT);
    clock.advance(DAY);
    directory.flush(&metrics, &RUNNING).unwrap();
    clock.advance(SETTLE - SECOND);
    clock.set(clock.now() + 3 * SECOND);
    directory.flush(&metrics, &RUNNING).unwrap();
    let day = midnight(2).date();
    let previous = path.join(body(midnight(1).date()));
    assert!(!previous.exists());
    clock.advance(SETTLE);
    directory.flush(&metrics, &RUNNING).unwrap();
    let value: Value = serde_json::from_slice(&fs::read(previous).unwrap()).unwrap();
    assert_eq!(value["counts"]["expired"], MAX_COUNT);
    assert_marker(&path, day);
    clock.advance(DAY);
    record(&metrics, DeliveryCount::Expired, MAX_COUNT);
    record(&metrics, DeliveryCount::Expired, 1);
    clock.advance(DAY);
    directory.flush(&metrics, &RUNNING).unwrap();
    assert_marker(&path, midnight(3).date());
    assert!(!path.join(body(midnight(3).date())).exists());
}

#[test]
fn replacement_directory_is_not_adopted_and_recovery_starts_partial() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("snapshots");
    let lease = root.path().join("lease");
    let (clock, metrics, mut directory) = boot(&path);
    assert!(Directory::open(&path, MetricsTier::Local, CELL).is_err());
    let state = path.join(STATE);
    assert_eq!(
        fs::metadata(&state).unwrap().permissions().mode() & 0o077,
        0
    );
    fs::rename(&path, &lease).unwrap();
    fs::write(&path, "not a directory").unwrap();
    clock.advance(DAY + SETTLE);
    assert!(directory.flush(&metrics, &RUNNING).is_err());
    metrics.unavailable();
    assert_eq!(fs::read_to_string(&path).unwrap(), "not a directory");
    assert!(!lease.join(body(midnight(1).date())).exists());

    fs::remove_file(&path).unwrap();
    fs::rename(&lease, &path).unwrap();
    directory.flush(&metrics, &RUNNING).unwrap();
    clock.advance(DAY);
    directory.flush(&metrics, &RUNNING).unwrap();
    assert!(!path.join(body(midnight(2).date())).exists());
    clock.advance(DAY);
    directory.flush(&metrics, &RUNNING).unwrap();
    assert!(path.join(body(midnight(3).date())).exists());
}

#[test]
fn rollback_correction_is_journaled_before_publication_and_survives_restart() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("snapshots");
    let (clock, metrics, mut directory) = boot(&path);
    clock.advance(DAY + 2 * SETTLE);
    directory.flush(&metrics, &RUNNING).unwrap();
    let published = path.join(body(midnight(1).date()));
    let original = fs::read(&published).unwrap();

    clock.set(midnight(2) + SETTLE);
    directory.flush(&metrics, &RUNNING).unwrap();
    assert_marker(&path, midnight(2).date());
    let blocked = path.join(marker(midnight(1).date()));
    assert!(!blocked.exists()); // No reentry into the previous date yet.
    fs::create_dir(&blocked).unwrap();
    clock.set(midnight(1) + SETTLE);
    assert!(directory.flush(&metrics, &RUNNING).is_err());
    drop(directory);
    fs::remove_dir(&blocked).unwrap();

    // Wall recovered before the next start: only the durable journal knows about Jan 1.
    let (_, restarted) = begin(midnight(3));
    let mut directory = local(&path);
    directory.flush(&restarted, &RUNNING).unwrap();
    assert_marker(&path, midnight(1).date());
    assert_eq!(fs::read(published).unwrap(), original);
    fs::remove_file(blocked).unwrap();
    drop(directory);
    assert!(local(&path).flush(&restarted, &RUNNING).is_err());
}

#[test]
fn durable_high_water_corrects_a_pruned_count_and_marks_age_separately() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("snapshots");
    let (clock, metrics, mut directory) = boot(&path);
    let day = midnight(1).date();
    clock.advance(DAY + SETTLE);
    directory.flush(&metrics, &RUNNING).unwrap();
    for _ in 0..2 {
        clock.advance(DAY);
        directory.flush(&metrics, &RUNNING).unwrap();
    }
    for _ in 0..32 {
        clock.advance(DAY);
        record(&metrics, DeliveryCount::Queued, 1);
    }
    // A volume interruption left later counts unavailable, but the old count ages out.
    metrics.unavailable();
    directory.flush(&metrics, &RUNNING).unwrap();
    assert!(!path.join(body(day)).exists());
    metrics.finish();
    directory.flush(&metrics, &RUNNING).unwrap();
    directory.finish(&RUNNING).unwrap();
    drop(directory);
    let (clock, restarted) = begin(midnight(1) + SECOND);
    let mut directory = local(&path);
    directory.flush(&restarted, &RUNNING).unwrap();
    for day in [day, midnight(2).date(), midnight(3).date()] {
        assert_marker(&path, day);
    }
    clock.set(midnight(1) + 800 * DAY);
    directory.flush(&restarted, &RUNNING).unwrap();
    assert_marker(&path, day); // An apparent leap cannot expire known evidence.
    clock.set(midnight(1) + SECOND);
    directory.flush(&restarted, &RUNNING).unwrap();
    for _ in 0..368 {
        clock.advance(DAY);
        record(&restarted, DeliveryCount::Queued, 1);
    }
    restarted.unavailable();
    directory.flush(&restarted, &RUNNING).unwrap();
    assert!(!path.join(marker(day)).exists());
}

#[tokio::test]
async fn committed_enqueue_and_deleted_rows_are_the_only_delivery_counts() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("snapshots");
    let config = Config::from_lookup(|key| match key {
        "FLARE_DB" => Some(root.path().join("db").display().to_string()),
        "FLARE_CELL_KEY" => Some(root.path().join("key").display().to_string()),
        "FLARE_UPLOAD_DIR" => Some(root.path().join("uploads").display().to_string()),
        "FLARE_BLOBS" => Some(format!("file://{}", root.path().join("blobs").display())),
        "FLARE_CELL_HOST" => Some(CELL.to_owned()),
        "FLARE_METRICS_DIR" => Some(path.display().to_string()),
        "FLARE_METRICS_TIER" => Some("staging".to_owned()),
        _ => None,
    })
    .unwrap();
    let clock = Clock::fixed(midnight(1) - SECOND);
    let app = AppState::open(config, clock.clone()).unwrap();
    let metrics = app.delivery_metrics.as_ref().unwrap();
    let now = clock.unix();
    let device = NewDeviceRow {
        device_id: "aaaaaaaaaaaaaaaaaaaaaaaaaa@localhost".parse().unwrap(),
        identity_key: [1; 32],
        subject_key: [2; 32],
        credential: b"private credential fixture".to_vec(),
        kind: DeviceKind::Device,
        not_after: None,
    };
    let Registered::New(mailbox_id) = app
        .store
        .account_create(device, vec![], None, now)
        .await
        .unwrap()
    else {
        panic!("expected a new mailbox");
    };
    let kind = ItemKind::Message;
    let old = now - Duration::days(31).whole_seconds();
    for _ in 0..2 {
        app.store
            .enqueue(mailbox_id, kind, None, b"old item".to_vec(), old)
            .await
            .unwrap();
    }
    assert!(metrics.begin());
    let mut directory =
        Directory::open(&path, app.config.metrics_tier, &app.config.cell_host).unwrap();
    directory.flush(metrics, &RUNNING).unwrap();
    clock.advance(SECOND);
    assert!(
        enqueue(&app, -1, kind, None, b"refused".to_vec())
            .await
            .is_err()
    );
    let first = sweeper::run_once(&app).await;
    assert_eq!(first[0].1, Ok(2));
    let queued = enqueue(
        &app,
        mailbox_id,
        kind,
        None,
        b"private payload fixture".to_vec(),
    )
    .await
    .unwrap();
    app.store.ack(mailbox_id, queued).await.unwrap();
    app.store
        .challenge_create("private nonce fixture".to_owned(), now, None)
        .await
        .unwrap();
    let second = sweeper::run_once(&app).await;
    assert_eq!(second[0].1, Ok(0));
    assert_eq!(second[1].1, Ok(1));
    clock.advance(DAY + SETTLE);
    directory.flush(metrics, &RUNNING).unwrap();
    let snapshot = path.join("delivery-2026-01-01.json");
    let raw = fs::read(&snapshot).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&raw).unwrap(),
        json!({
            "metric": "flare_delivery_window_v1",
            "sourceTier": "staging",
            "sourceCell": CELL,
            "windowStart": "2026-01-01T00:00:00Z",
            "counts": {"queued": 1, "expired": 2}
        })
    );
    assert_eq!(
        fs::metadata(snapshot).unwrap().permissions().mode() & 0o077,
        0
    );
}

#[test]
fn a_successful_commit_that_crosses_the_boundary_withholds_both_dates() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("snapshots");
    let (clock, metrics, mut directory) = boot(&path);
    clock.advance(DAY - SECOND);
    let held = metrics.reserve(DeliveryCount::Queued, 7).unwrap();
    clock.advance(SECOND + SETTLE);
    directory.flush(&metrics, &RUNNING).unwrap();
    assert!(!path.join(body(midnight(1).date())).exists());
    held.committed();
    directory.flush(&metrics, &RUNNING).unwrap();
    assert_marker(&path, midnight(1).date());
    assert_marker(&path, midnight(2).date());
}

#[tokio::test]
async fn sqlite_commit_is_attributed_before_its_async_caller_resumes() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("snapshots");
    let (clock, metrics, mut directory) = boot(&path);
    let metrics = Arc::new(metrics);
    let store = SqliteStore::open(&root.path().join("db"))
        .unwrap()
        .with_delivery_metrics(Some(Arc::clone(&metrics)));
    let (entered, started) = oneshot::channel();
    let write = store.write_delivery(
        DeliveryCount::Queued,
        |&count| count,
        move |tx| {
            tx.execute_batch("CREATE TABLE measured (n INTEGER)")?;
            let _ = entered.send(());
            Ok(7)
        },
    );
    let mut write = std::pin::pin!(write);
    assert!(
        poll_fn(|cx| Poll::Ready(write.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    started.await.unwrap();
    // The same writer lock proves the previous commit completed even
    // though its caller has not been polled to receive the result yet.
    store.write(|_| Ok(())).await.unwrap();
    clock.advance(DAY + SETTLE);
    directory.flush(&metrics, &RUNNING).unwrap();
    let day = path.join(body(midnight(1).date()));
    let value: Value = serde_json::from_slice(&fs::read(day).unwrap()).unwrap();
    assert_eq!(value["counts"]["queued"], 7);
    assert_eq!(write.await.unwrap(), 7);
}
