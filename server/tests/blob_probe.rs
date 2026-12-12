//! The monitor's `degraded` (docs/guidelines/observability.md O5, O6): a
//! blob store that fails leaves the cell up and is named, why is logged
//! once for each probe, the probe is bounded in time, made by one caller at
//! a time and kept ten seconds, whoever hangs up; only storage is a 503.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use flare_server::address::BlobId;
use flare_server::blobs::{BlobBackend, BlobError, ByteStream};
use flare_server::config::BlobLocation;
use flare_server::obs::{self, Health};
use flare_server::state::AppState;
use serde_json::{Value, json};
use support::TestCell;
use tokio::time::{Instant, sleep, timeout};
use tracing::subscriber::DefaultGuard;

/// What a subscriber wrote, shared with the test.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn capture() -> (Lines, DefaultGuard) {
    let lines = Lines::default();
    let writer = lines.clone();
    let guard = tracing::subscriber::set_default(obs::subscriber(move || writer.clone()));
    (lines, guard)
}

/// A backend whose reads are counted, and answered `answer` after `delay`.
struct Probed {
    reads: AtomicUsize,
    delay: Duration,
    fails: bool,
}

impl Probed {
    fn new(delay: Duration, fails: bool) -> Arc<Probed> {
        Arc::new(Probed {
            reads: AtomicUsize::new(0),
            delay,
            fails,
        })
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl BlobBackend for Probed {
    async fn put_file(&self, _: &BlobId, _: &Path) -> Result<(), BlobError> {
        Ok(())
    }

    async fn get_range(&self, _: &BlobId, _: u64, _: u64) -> Result<ByteStream, BlobError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        sleep(self.delay).await;
        if self.fails {
            Err(BlobError::Io(std::io::Error::other("down")))
        } else {
            Err(BlobError::NotFound)
        }
    }

    async fn delete(&self, _: &BlobId) -> Result<(), BlobError> {
        Ok(())
    }
}

/// A backend whose reads never answer.
struct Hangs;

#[async_trait]
impl BlobBackend for Hangs {
    async fn put_file(&self, _: &BlobId, _: &Path) -> Result<(), BlobError> {
        Ok(())
    }

    async fn get_range(&self, _: &BlobId, _: u64, _: u64) -> Result<ByteStream, BlobError> {
        std::future::pending().await
    }

    async fn delete(&self, _: &BlobId) -> Result<(), BlobError> {
        Ok(())
    }
}

/// The cell's state with `backend` as its blob store.
fn with_backend(cell: &TestCell, backend: Arc<dyn BlobBackend>) -> AppState {
    let mut state = cell.state.clone();
    state.blobs = backend;
    state
}

fn blob_dir(cell: &TestCell) -> std::path::PathBuf {
    match &cell.state.config.blobs {
        BlobLocation::File(dir) => dir.clone(),
        BlobLocation::S3 { .. } => panic!("a test cell keeps blobs in a directory"),
    }
}

async fn monitor(cell: &TestCell) -> (StatusCode, String, Value) {
    let request = Request::get("/v1/monitor").body(Body::empty()).unwrap();
    let answer = cell.send(request).await;
    let id = answer.headers[obs::REQUEST_ID].to_str().unwrap().to_owned();
    (answer.status, id, answer.json())
}

fn degraded() -> Health {
    Health::Up {
        degraded: vec!["blobs"],
    }
}

#[tokio::test]
async fn monitor_names_a_failing_blob_store_in_degraded() {
    let cell = TestCell::start().await;
    let (lines, _guard) = capture();
    let dir = blob_dir(&cell);
    std::fs::remove_dir(&dir).unwrap();
    std::fs::write(&dir, b"not a directory").unwrap();
    let (status, id, body) = monitor(&cell).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"status": "ok", "degraded": ["blobs"]}));
    let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    let checks: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["message"] == "blob check")
        .collect();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0]["code"], "blob_probe_io");
    assert_eq!(checks[0]["request_id"], id.as_str());

    let removed = TestCell::start().await;
    std::fs::remove_dir(blob_dir(&removed)).unwrap();
    let (status, _, body) = monitor(&removed).await;
    assert_eq!(
        (status, &body["degraded"]),
        (StatusCode::OK, &json!(["blobs"]))
    );
    let db = removed.state.config.db.clone();
    std::fs::remove_file(db).unwrap();
    let (status, _, body) = monitor(&removed).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["detail"], "storage");
}

#[tokio::test(start_paused = true)]
async fn health_names_blobs_when_the_backend_hangs() {
    // Every test here holds a subscriber, so none decides alone what a
    // probe's line is written to.
    let (_lines, _guard) = capture();
    let cell = TestCell::start().await;
    let state = with_backend(&cell, Arc::new(Hangs));
    let began = Instant::now();
    assert_eq!(obs::health(&state).await, degraded());
    let elapsed = began.elapsed();
    assert!(
        elapsed >= Duration::from_secs(2) && elapsed < Duration::from_secs(3),
        "{elapsed:?}"
    );
}

#[tokio::test]
async fn the_blob_probe_is_kept_for_ten_seconds() {
    let (_lines, _guard) = capture();
    let cell = TestCell::start().await;
    let backend = Probed::new(Duration::ZERO, false);
    let state = with_backend(&cell, backend.clone());
    let healthy = Health::Up {
        degraded: Vec::new(),
    };
    assert_eq!(obs::health(&state).await, healthy);
    assert_eq!(obs::health(&state).await, healthy);
    assert_eq!(backend.reads(), 1);
    cell.advance(10);
    assert_eq!(obs::health(&state).await, healthy);
    assert_eq!(backend.reads(), 2);

    let failing = TestCell::start().await;
    let backend = Probed::new(Duration::ZERO, true);
    let state = with_backend(&failing, backend.clone());
    assert_eq!(obs::health(&state).await, degraded());
    failing.advance(9);
    assert_eq!(obs::health(&state).await, degraded());
    assert_eq!(backend.reads(), 1);
    failing.advance(1);
    assert_eq!(obs::health(&state).await, degraded());
    assert_eq!(backend.reads(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_probe_is_made_once_and_outlives_its_caller() {
    let (_lines, _guard) = capture();
    let cell = TestCell::start().await;
    let backend = Probed::new(Duration::from_secs(1), false);
    let state = with_backend(&cell, backend.clone());
    let mut calls = tokio::task::JoinSet::new();
    for _ in 0..10 {
        let state = state.clone();
        calls.spawn(async move { obs::health(&state).await });
    }
    while let Some(answer) = calls.join_next().await {
        assert_eq!(
            answer.unwrap(),
            Health::Up {
                degraded: Vec::new()
            }
        );
    }
    assert_eq!(backend.reads(), 1);

    let other = TestCell::start().await;
    let backend = Probed::new(Duration::from_secs(1), false);
    let state = with_backend(&other, backend.clone());
    let dropped = timeout(Duration::from_millis(500), obs::health(&state)).await;
    assert!(dropped.is_err());
    assert_eq!(
        obs::health(&state).await,
        Health::Up {
            degraded: Vec::new()
        }
    );
    assert_eq!(backend.reads(), 1);
}
