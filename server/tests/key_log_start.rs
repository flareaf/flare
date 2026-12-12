//! The directory's key log at start (docs/guidelines/keys.md K5; cells.md
//! C4): the VRF key is pinned, refused when it is the cell key or when the
//! log holds leaves and nothing is pinned, and the log is rebuilt for the
//! accounts and handles a database had, in the order of their slots.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::os::unix::fs::PermissionsExt;

use axum::http::StatusCode;
use flare_server::config::ConfigError;
use flare_server::keylog::leaf::{Kind, Leaf};
use flare_server::keylog::log::SETTLE_SECS;
use flare_server::state::{AppState, Clock, StartError};
use support::cells::cell_config;
use support::client::TestClient;
use support::keylog::{
    bytes, directory_key, from_wire, get, opening_for, pin_vrf_key, reopen_cell, take_handle,
    verify_lookup,
};
use support::{START, TestCell};
use time::OffsetDateTime;

fn clock() -> Clock {
    Clock::fixed(OffsetDateTime::from_unix_timestamp(START).unwrap())
}

/// A key file of `seed` at `path`, its owner's alone.
fn seed_at(path: &std::path::Path, seed: [u8; 32]) {
    std::fs::write(path, seed).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[tokio::test]
async fn the_directory_pins_its_vrf_key() {
    let dir = tempfile::tempdir().unwrap();
    let public = |state: &AppState| state.vrf.as_ref().unwrap().public();
    let first = AppState::open(cell_config(dir.path(), &[]), clock()).unwrap();
    let pinned = public(&first);
    drop(first);
    let again = AppState::open(cell_config(dir.path(), &[]), clock()).unwrap();
    assert_eq!(public(&again), pinned);
    assert_eq!(again.store.log_view(i64::MAX, None).await.unwrap().size, 1);
    drop(again);
    let path = dir.path().join("flare-vrf.key");
    seed_at(&path, [0x42; 32]);
    let refused = AppState::open(cell_config(dir.path(), &[]), clock());
    assert!(matches!(
        refused.err(),
        Some(StartError::Config(ConfigError::WrongVrfKey { .. }))
    ));
    std::fs::remove_file(&path).unwrap();
    let refused = AppState::open(cell_config(dir.path(), &[]), clock());
    assert!(matches!(
        refused.err(),
        Some(StartError::Config(ConfigError::MissingVrfKey { .. }))
    ));
    assert!(!path.exists());
}

#[tokio::test]
async fn a_vrf_key_that_is_the_cell_key_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    seed_at(&dir.path().join("cell.key"), [0x31; 32]);
    seed_at(&dir.path().join("flare-vrf.key"), [0x31; 32]);
    let refused = AppState::open(cell_config(dir.path(), &[]), clock());
    assert!(matches!(
        refused.err(),
        Some(StartError::Config(ConfigError::Invalid {
            name: "FLARE_VRF_KEY",
            reason: "must not be the cell key",
        }))
    ));
}

#[tokio::test]
async fn no_vrf_key_is_made_beside_leaves_nothing_pinned() {
    let dir = tempfile::tempdir().unwrap();
    drop(AppState::open(cell_config(dir.path(), &[]), clock()).unwrap());
    let conn = rusqlite::Connection::open(dir.path().join("flare.db")).unwrap();
    conn.execute("UPDATE cell SET vrf_public_key = NULL", [])
        .unwrap();
    drop(conn);
    let path = dir.path().join("flare-vrf.key");
    // With the file there, and with it gone: either way the key would not
    // be one the log's first leaf was made with for certain.
    for present in [true, false] {
        if !present {
            std::fs::remove_file(&path).unwrap();
        }
        let refused = AppState::open(cell_config(dir.path(), &[]), clock());
        assert!(
            matches!(
                refused.err(),
                Some(StartError::Config(ConfigError::MissingVrfKey { .. }))
            ),
            "present: {present}"
        );
    }
    assert!(!path.exists());
}

#[tokio::test]
async fn the_log_is_rebuilt_for_existing_accounts_and_handles() {
    let mut cell = TestCell::start().await;
    let sam = TestClient::new_account(&cell).await;
    for _ in 1..8 {
        TestClient::new_account(&cell).await;
    }
    assert_eq!(take_handle(&cell, &sam, "sam").await.status, StatusCode::OK);
    reopen_cell(&mut cell, true);
    cell.advance(SETTLE_SECS);
    let page = get(&cell, "/v1/key-log/leaves?start=0").await.json();
    let leaves: Vec<Leaf> = page["leaves"]
        .as_array()
        .unwrap()
        .iter()
        .map(|wire| from_wire(&bytes(wire)).unwrap())
        .collect();
    let kinds: Vec<Kind> = leaves.iter().map(|leaf| leaf.kind).collect();
    let mut expected = vec![Kind::Key];
    expected.extend([Kind::Account; 8]);
    expected.push(Kind::Binding);
    assert_eq!(kinds, expected);
    // In the order of their slots: an order by key or by creation would
    // tell how two names sort.
    let accounts = leaves.iter().filter(|leaf| leaf.kind == Kind::Account);
    let slots: Vec<[u8; 32]> = accounts.map(|leaf| leaf.slot).collect();
    assert!(slots.windows(2).all(|pair| pair[0] < pair[1]), "{slots:?}");
    let cell_key = directory_key(&cell).await;
    let vrf_key = pin_vrf_key(&cell, &cell_key).await;
    let record = get(&cell, "/v1/handles/sam").await.json();
    assert!(verify_lookup(&record, "sam", &cell_key, &vrf_key));
    assert_ne!(
        bytes::<32>(&record["log_proof"]["opening"]),
        opening_for(&sam, "sam")
    );
    reopen_cell(&mut cell, false);
    cell.advance(SETTLE_SECS);
    let head = get(&cell, "/v1/key-log/head").await.json();
    assert_eq!(head["size"], 10);
}
