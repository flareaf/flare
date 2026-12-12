//! `GET /v1/cell` on a single cell (docs/guidelines/cells.md C1, C2): the
//! cell names itself, its server and the key it signs with, and what it
//! offers.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use flare_server::config::{Config, ConfigError};
use flare_server::state::{AppState, Clock};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

/// The cell `eu1.test` with its key and database in `dir`, and `extra`
/// settings on top.
fn open(dir: &TempDir, extra: &[(&str, &str)]) -> AppState {
    let key = dir.path().join("cell.key").display().to_string();
    let db = dir.path().join("flare.db").display().to_string();
    let uploads = dir.path().join("uploads").display().to_string();
    let blobs = format!("file://{}", dir.path().join("blobs").display());
    let config = Config::from_lookup(|name| match name {
        "FLARE_CELL_HOST" => Some("eu1.test".to_owned()),
        "FLARE_CELL_KEY" => Some(key.clone()),
        "FLARE_DB" => Some(db.clone()),
        "FLARE_UPLOAD_DIR" => Some(uploads.clone()),
        "FLARE_BLOBS" => Some(blobs.clone()),
        _ => {
            let found = extra.iter().find(|(key, _)| *key == name);
            found.map(|(_, value)| (*value).to_owned())
        }
    });
    AppState::open(config.unwrap(), Clock::system()).unwrap()
}

async fn describe(state: AppState) -> Value {
    let request = Request::get("/v1/cell").body(Body::empty()).unwrap();
    let response = flare_server::app(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn cell_describes_itself() {
    let dir = tempfile::tempdir().unwrap();
    let cell = describe(open(&dir, &[])).await;
    assert_eq!(cell["host"], "eu1.test");
    assert_eq!(cell["server"], "eu1.test");
    assert_eq!(cell["directory"], "eu1.test");
    let public_key = cell["public_key"].as_str().unwrap();
    assert_eq!(URL_SAFE_NO_PAD.decode(public_key).unwrap().len(), 32);
    let itself = json!({"host": "eu1.test", "public_key": public_key});
    assert_eq!(cell["cells"], json!([itself]));
    assert_eq!(cell["media"], false);
    assert_eq!(cell["calls"], false);
    assert_eq!(cell["agents"], false);
}

#[tokio::test]
async fn server_name_comes_from_config() {
    let dir = tempfile::tempdir().unwrap();
    let cell = describe(open(&dir, &[("FLARE_SERVER", "flare.test")])).await;
    assert_eq!(cell["server"], "flare.test");
    assert_eq!(cell["host"], "eu1.test");
}

#[tokio::test]
async fn media_comes_from_its_setting() {
    let dir = tempfile::tempdir().unwrap();
    let cell = describe(open(&dir, &[("FLARE_MEDIA", "on")])).await;
    assert_eq!(cell["media"], true);
    assert_eq!(cell["calls"], false);
}

#[tokio::test]
async fn no_backup_route_exists() {
    let dir = tempfile::tempdir().unwrap();
    let state = open(&dir, &[]);
    let path = format!("/v1/backups/{}", "A".repeat(43));
    for method in ["PUT", "GET", "DELETE"] {
        let request = Request::builder()
            .method(method)
            .uri(&path)
            .body(Body::empty())
            .unwrap();
        let app = flare_server::app(state.clone());
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method}");
    }
    let cell = describe(state).await;
    assert!(cell.get("backups").is_none());
}

#[tokio::test]
async fn agents_come_from_their_setting() {
    let dir = tempfile::tempdir().unwrap();
    let cell = describe(open(&dir, &[("FLARE_AGENTS", "on")])).await;
    assert_eq!(cell["agents"], true);
    assert_eq!(cell["media"], false);
}

#[tokio::test]
async fn max_attachment_bytes_comes_from_its_setting() {
    let dir = tempfile::tempdir().unwrap();
    let cell = describe(open(&dir, &[])).await;
    assert_eq!(cell["max_attachment_bytes"], 104_857_600);
    let dir = tempfile::tempdir().unwrap();
    let cell = describe(open(&dir, &[("FLARE_MAX_BLOB_BYTES", "2000000")])).await;
    assert_eq!(cell["max_attachment_bytes"], 2_000_000);
}

#[tokio::test]
async fn link_previews_are_off_unless_explicitly_offered() {
    let dir = tempfile::tempdir().unwrap();
    let cell = describe(open(&dir, &[])).await;
    assert_eq!(cell["link_previews"], false);
    let dir = tempfile::tempdir().unwrap();
    let cell = describe(open(&dir, &[("FLARE_LINK_PREVIEWS", "off")])).await;
    assert_eq!(cell["link_previews"], false);
    // Media never confers previews, nor previews media.
    let dir = tempfile::tempdir().unwrap();
    let cell = describe(open(&dir, &[("FLARE_MEDIA", "on")])).await;
    assert_eq!(
        (&cell["media"], &cell["link_previews"]),
        (&json!(true), &json!(false))
    );

    let dir = tempfile::tempdir().unwrap();
    let cell = describe(open(&dir, &[("FLARE_LINK_PREVIEWS", "on")])).await;
    assert_eq!(
        (&cell["media"], &cell["link_previews"]),
        (&json!(false), &json!(true))
    );
    // One public boolean: no URL, user data or consent joins the description.
    let mut keys: Vec<&str> = cell
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    let expected = [
        "agents",
        "calls",
        "cells",
        "directory",
        "host",
        "link_previews",
        "max_attachment_bytes",
        "media",
        "public_key",
        "server",
    ];
    assert_eq!(keys, expected);

    for wrong in ["yes", "1", "ON", "true"] {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("cell.key").display().to_string();
        let config = Config::from_lookup(|name| match name {
            "FLARE_CELL_HOST" => Some("eu1.test".to_owned()),
            "FLARE_CELL_KEY" => Some(key.clone()),
            "FLARE_LINK_PREVIEWS" => Some(wrong.to_owned()),
            _ => None,
        });
        assert!(
            matches!(
                config,
                Err(ConfigError::Invalid {
                    name: "FLARE_LINK_PREVIEWS",
                    ..
                })
            ),
            "{wrong:?} must be refused"
        );
    }
}

#[tokio::test]
async fn calls_follow_the_turn_relay() {
    let dir = tempfile::tempdir().unwrap();
    let turn = [
        ("FLARE_TURN_KEY_ID", "key-test"),
        ("FLARE_TURN_API_TOKEN", "secret-test"),
    ];
    let cell = describe(open(&dir, &turn)).await;
    assert_eq!(cell["calls"], true);
    assert_eq!(cell["media"], false);
}

#[tokio::test]
async fn public_key_is_stable_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let first = describe(open(&dir, &[])).await;
    let second = describe(open(&dir, &[])).await;
    assert_eq!(first["public_key"], second["public_key"]);
}
