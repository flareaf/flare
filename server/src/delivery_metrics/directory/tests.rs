//! Durable count publication and correction evidence (docs/guidelines/delivery.md D2–D4).

#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::symlink;

use serde_json::{Value, json};
use time::Duration;

use super::*;
use crate::{delivery_metrics::SETTLE, state::Clock};

static RUNNING: AtomicBool = AtomicBool::new(false);
const CELL: &str = "cell.test";
const START: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;

fn start_at(wall: OffsetDateTime) -> (Clock, DeliveryMetrics) {
    let clock = Clock::fixed(wall);
    let metrics = DeliveryMetrics::new(clock.clone());
    assert!(metrics.begin());
    (clock, metrics)
}

fn boot(path: &Path) -> (Clock, DeliveryMetrics, Directory<'_>) {
    let (clock, metrics) = start_at(START - Duration::SECOND);
    let mut directory = Directory::open(path, MetricsTier::Local, CELL).unwrap();
    directory.flush(&metrics, &RUNNING).unwrap();
    clock.advance(Duration::SECOND);
    directory.flush(&metrics, &RUNNING).unwrap();
    (clock, metrics, directory)
}

#[test]
fn directory_is_private_and_cannot_be_a_symlink() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("snapshots");
    drop(Directory::open(&target, MetricsTier::Local, CELL).unwrap());
    let metadata = fs::metadata(&target).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o077, 0);
    let alias = root.path().join("alias");
    symlink(&target, &alias).unwrap();
    assert!(Directory::open(&alias, MetricsTier::Local, CELL).is_err());
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(Directory::open(&target, MetricsTier::Local, CELL).is_err());
}

#[test]
fn a_settled_day_after_correcting_a_fast_startup_clock_is_kept_by_elapsed_age() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("snapshots");
    let (clock, metrics) = start_at(START + Duration::days(60));
    let mut directory = Directory::open(&path, MetricsTier::Local, CELL).unwrap();
    directory.flush(&metrics, &RUNNING).unwrap();
    clock.set(START);
    directory.flush(&metrics, &RUNNING).unwrap();
    clock.advance(Duration::DAY);
    directory.flush(&metrics, &RUNNING).unwrap();
    clock.advance(Duration::DAY + SETTLE);
    metrics.finish();
    directory.flush(&metrics, &RUNNING).unwrap();
    directory.finish(&RUNNING).unwrap();
    drop(directory);

    let count = path.join("delivery-1970-01-02.json");
    let original = fs::read(&count).unwrap();
    assert!(!path.join("delivery-1970-01-02.withheld.json").exists());
    let (clock, restarted) = start_at(clock.now());
    let mut directory = Directory::open(&path, MetricsTier::Local, CELL).unwrap();
    clock.advance(Duration::days(30));
    directory.flush(&restarted, &RUNNING).unwrap();
    assert_eq!(fs::read(&count).unwrap(), original);
    clock.advance(Duration::days(2));
    directory.flush(&restarted, &RUNNING).unwrap();
    assert!(!count.exists());
}

#[test]
fn unrelated_correction_during_staging_allows_retry_without_lowering_high_water() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("snapshots");
    let (clock, metrics, mut directory) = boot(&path);
    clock.advance(Duration::DAY + SETTLE);
    let count = path.join("delivery-1970-01-01.json");
    directory
        .flush_claiming(&metrics, &RUNNING, |day| {
            clock.set(clock.now() + Duration::seconds(3));
            metrics.claim(day)
        })
        .unwrap();
    assert!(!count.exists());
    assert_eq!(
        directory.load().unwrap().unwrap().high_water_day,
        Some(START.date().to_julian_day())
    );

    directory.flush(&metrics, &RUNNING).unwrap();
    let body: Value = serde_json::from_slice(&fs::read(count).unwrap()).unwrap();
    assert_eq!(body["counts"], json!({"queued":0,"expired":0}));
    assert!(!path.join("delivery-1970-01-01.withheld.json").exists());
    assert!(path.join("delivery-1970-01-02.withheld.json").is_file());
}

#[test]
fn a_link_failure_keeps_the_claim_and_withholds_the_existing_body() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("snapshots");
    let (clock, metrics, mut directory) = boot(&path);
    clock.advance(Duration::DAY + SETTLE);
    let count = path.join("delivery-1970-01-01.json");
    fs::write(&count, "existing fixture").unwrap();
    assert!(directory.flush(&metrics, &RUNNING).is_err());
    directory.flush(&metrics, &RUNNING).unwrap();
    assert!(path.join("delivery-1970-01-01.withheld.json").is_file());
    assert_eq!(fs::read_to_string(count).unwrap(), "existing fixture");
    assert!(
        directory
            .load()
            .unwrap()
            .unwrap()
            .claims
            .contains_key(&START.date().to_julian_day())
    );
}
