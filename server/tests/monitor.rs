//! The monitor probe through the served router (docs/threesix-lineage.md
//! "Kept as is"): the service answers `ok`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use flare_server::config::Config;
use flare_server::state::{AppState, Clock};
use http_body_util::BodyExt;
use tower::ServiceExt;

async fn get(path: &str) -> (StatusCode, serde_json::Value) {
    // The cell writes its key, its database, its uploads and its blobs where
    // the settings say; keep them out of server/.
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("cell.key").display().to_string();
    let db = dir.path().join("flare.db").display().to_string();
    let uploads = dir.path().join("uploads").display().to_string();
    let blobs = format!("file://{}", dir.path().join("blobs").display());
    let config = Config::from_lookup(|name| match name {
        "FLARE_CELL_KEY" => Some(key.clone()),
        "FLARE_DB" => Some(db.clone()),
        "FLARE_UPLOAD_DIR" => Some(uploads.clone()),
        "FLARE_BLOBS" => Some(blobs.clone()),
        // Not the free space of the machine the test runs on.
        "FLARE_BLOB_MIN_FREE_BYTES" => Some("1".to_owned()),
        _ => None,
    });
    let state = AppState::open(config.unwrap(), Clock::system()).unwrap();
    let request = Request::get(path).body(Body::empty()).unwrap();
    let response = flare_server::app(state).oneshot(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn monitor_answers_ok() {
    let (status, body) = get("/v1/monitor").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({"status": "ok"}));
}
