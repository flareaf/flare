//! The directory cell and the cell signature (docs/guidelines/cells.md C5,
//! C6; keys.md K1): a peer the peers file lists records an account's home
//! on the directory over a nonce the directory gave, the directory alone
//! writes homes and the key log, and a cell that is not it tells it first.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::future::IntoFuture;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use flare_server::cells::directory::announce_home;
use flare_server::config::ConfigError;
use flare_server::error::ApiError;
use flare_server::keylog::log;
use flare_server::refusal::{self, NOT_A_CELL};
use flare_server::service::pairing::cell_number;
use flare_server::state::{AppState, Clock, StartError};
use serde_json::json;
use support::agent::TestHost;
use support::cells::{
    Answer, PeerFile, StubPeer, cell_config, cell_listing, own_key, write_cell_key,
};
use support::client::{TestClient, b64url, random_bytes};
use support::keylog::{binding_for, take_handle};
use support::logs::capture;
use support::peer::{TestPeer, fresh, home_path};
use support::{START, TestCell, TestResponse};
use time::OffsetDateTime;

const PEER: &str = "peer.test";

fn identity() -> String {
    b64url(&random_bytes(32))
}

fn refused(response: &TestResponse, detail: &str) {
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_eq!(response.json()["detail"], detail);
}

async fn get(cell: &TestCell, path: &str) -> TestResponse {
    cell.send(Request::get(path).body(Body::empty()).unwrap())
        .await
}

/// The log's size once it has settled.
async fn log_size(cell: &TestCell) -> u64 {
    cell.advance(log::SETTLE_SECS);
    get(cell, "/v1/key-log/head").await.json()["size"]
        .as_u64()
        .unwrap()
}

#[tokio::test]
async fn signed_peer_request_is_accepted() {
    let peer = TestPeer::new(PEER, 1);
    let cell = cell_listing(&[peer.entry()], &[]).await;
    let key = identity();
    let first = peer.put_home(&cell, &key, PEER).await;
    assert_eq!(first.status, StatusCode::NO_CONTENT);
    // The answer carries the nonce that signs the next request.
    let next = first.headers["flare-nonce"].to_str().unwrap();
    let (body, path) = (json!({"home": PEER}), home_path(&key));
    let again = peer.call(&cell, &cell.host, (Method::PUT, &path), Some(&body), next);
    assert_eq!(again.await.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn unsigned_peer_request_is_403() {
    let peer = TestPeer::new(PEER, 1);
    let cell = cell_listing(&[peer.entry()], &[]).await;
    let request = Request::put(home_path(&identity()))
        .header("host", &cell.host)
        .header("content-type", "application/json");
    let body = Body::from(json!({"home": PEER}).to_string());
    refused(
        &cell.send(request.body(body).unwrap()).await,
        NOT_A_CELL.detail,
    );
}

#[tokio::test]
async fn unknown_cell_is_403() {
    let peer = TestPeer::new(PEER, 1);
    let cell = cell_listing(&[peer.entry()], &[]).await;
    let stranger = TestPeer::new("stranger.test", 2);
    let response = stranger.put_home(&cell, &identity(), "stranger.test").await;
    refused(&response, NOT_A_CELL.detail);
    // A listed host, signed for by a key the file does not list for it.
    let posing = TestPeer::new(PEER, 1);
    refused(
        &posing.put_home(&cell, &identity(), PEER).await,
        NOT_A_CELL.detail,
    );
}

#[tokio::test]
async fn a_request_signed_for_another_host_is_403() {
    let peer = TestPeer::new(PEER, 1);
    let cell = cell_listing(&[peer.entry()], &[]).await;
    let key = identity();
    let (body, path) = (json!({"home": PEER}), home_path(&key));
    let nonce = fresh(&cell).await;
    let other = peer.call(
        &cell,
        "other.test",
        (Method::PUT, &path),
        Some(&body),
        &nonce,
    );
    refused(&other.await, NOT_A_CELL.detail);
    let again = peer.put_home(&cell, &key, PEER).await;
    assert_eq!(again.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn home_set_twice_same_cell_is_204() {
    let peer = TestPeer::new(PEER, 1);
    let cell = cell_listing(&[peer.entry()], &[]).await;
    let key = identity();
    for _ in 0..2 {
        let response = peer.put_home(&cell, &key, PEER).await;
        assert_eq!(response.status, StatusCode::NO_CONTENT);
    }
}

#[tokio::test]
async fn home_set_twice_other_cell_is_409() {
    let (one, two) = (TestPeer::new("one.test", 1), TestPeer::new("two.test", 2));
    let cell = cell_listing(&[one.entry(), two.entry()], &[]).await;
    let key = identity();
    let first = one.put_home(&cell, &key, "one.test").await;
    assert_eq!(first.status, StatusCode::NO_CONTENT);
    let second = two.put_home(&cell, &key, "two.test").await;
    assert_eq!(second.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn home_set_for_another_cell_than_the_signer_is_403() {
    let (one, two) = (TestPeer::new("one.test", 1), TestPeer::new("two.test", 2));
    let cell = cell_listing(&[one.entry(), two.entry()], &[]).await;
    let key = [7; 32];
    let response = one.put_home(&cell, &b64url(&key), "two.test").await;
    refused(&response, "the home is not the signer");
    assert_eq!(cell.state.store.home_get(key).await.unwrap(), None);
}

#[tokio::test]
async fn home_set_appends_one_log_leaf() {
    let peer = TestPeer::new(PEER, 1);
    let cell = cell_listing(&[peer.entry()], &[]).await;
    let key = identity();
    assert_eq!(log_size(&cell).await, 1);
    peer.put_home(&cell, &key, PEER).await;
    assert_eq!(log_size(&cell).await, 2);
    peer.put_home(&cell, &key, PEER).await;
    assert_eq!(log_size(&cell).await, 2);
}

#[tokio::test]
async fn home_set_on_a_cell_that_is_not_the_directory_is_403() {
    let peer = TestPeer::new(PEER, 1);
    let under_peer = [("FLARE_DIRECTORY", PEER.to_owned())];
    let cell = cell_listing(&[peer.entry()], &under_peer).await;
    let key = identity();
    refused(
        &peer.put_home(&cell, &key, PEER).await,
        "not the directory cell",
    );
    refused(&peer.get_home(&cell, &key).await, "not the directory cell");
    let view = cell.state.store.log_view(i64::MAX, None).await.unwrap();
    assert_eq!(view.size, 0);
}

#[tokio::test]
async fn cell_home_found_and_missing() {
    let peer = TestPeer::new(PEER, 1);
    let cell = cell_listing(&[peer.entry()], &[]).await;
    let key = identity();
    peer.put_home(&cell, &key, PEER).await;
    let found = peer.get_home(&cell, &key).await;
    assert_eq!(found.status, StatusCode::OK);
    assert_eq!(found.json()["home"], PEER);
    let missing = peer.get_home(&cell, &identity()).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let short = peer.get_home(&cell, &b64url(&random_bytes(31))).await;
    assert_eq!(short.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn describe_lists_peers() {
    let (z, a) = (TestPeer::new("z.test", 2), TestPeer::new("a.test", 1));
    let cell = cell_listing(&[z.entry(), a.entry()], &[]).await;
    let described = get(&cell, "/v1/cell").await.json();
    let cells = described["cells"].as_array().unwrap();
    let hosts: Vec<&str> = cells.iter().map(|c| c["host"].as_str().unwrap()).collect();
    assert_eq!(hosts, ["cell.test", "a.test", "z.test"]);
    let key = b64url(&a.key.verifying_key().to_bytes());
    assert_eq!(cells[1]["public_key"], key);
    assert_eq!(cells[0]["public_key"], described["public_key"]);
    assert_eq!(described["directory"], "cell.test");
}

#[tokio::test]
async fn pairing_code_starts_with_the_cell_number() {
    let three = [("FLARE_CELL_NUMBER", "3".to_owned())];
    let numbered = TestCell::start_with_settings("cell.test", &three).await;
    assert_eq!(cell_number(&numbered.state), 3);
    let (_, code) = TestHost::new().open(&numbered).await;
    assert!(code.starts_with('3'), "{code}");
    let plain = TestCell::start().await;
    assert_eq!(cell_number(&plain.state), 0);
    let (_, code) = TestHost::new().open(&plain).await;
    assert!(code.starts_with('0'), "{code}");
}

/// A cell whose directory is `dir`, which the peers file lists.
async fn under(dir: &StubPeer) -> TestCell {
    cell_listing(&[dir.entry()], &[("FLARE_DIRECTORY", dir.host.clone())]).await
}

#[tokio::test]
async fn peer_redirect_is_not_followed() {
    let elsewhere = StubPeer::start("elsewhere.test", 2).await;
    let dir = StubPeer::start(PEER, 1).await;
    let key = [5; 32];
    let path = home_path(&b64url(&key));
    let mut moved = Answer::status(StatusCode::TEMPORARY_REDIRECT);
    moved
        .headers
        .push(("location", format!("{}{path}", elsewhere.url)));
    dir.answer(Method::PUT, &path, moved);
    let cell = under(&dir).await;
    let announced = announce_home(&cell.state, key).await;
    assert!(matches!(announced, Err(ApiError::Unavailable(_))));
    assert_eq!(dir.asked().len(), 1);
    assert!(elsewhere.asked().is_empty());
    assert_eq!(elsewhere.challenges(), 0);
}

#[tokio::test]
async fn a_cell_whose_directory_is_away_answers_handles_and_new_accounts_503() {
    let away = ("dir.test", [9; 32], 1, Some("http://127.0.0.1:9"));
    let under_away = [("FLARE_DIRECTORY", "dir.test".to_owned())];
    let cell = cell_listing(&[away], &under_away).await;
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    assert_eq!(get(&cell, "/v1/handles/x").await.status, unavailable);
    let head = Request::head("/v1/handles/x").body(Body::empty()).unwrap();
    assert_eq!(cell.send(head).await.status, unavailable);
    let client = TestClient::generate();
    let (body, identity_key) = (client.account_body(), client.identity.verifying_key());
    let made = client.register(&cell, "/v1/accounts", &body).await;
    assert_eq!(made.status, unavailable);
    let exists = cell.state.store.account_exists(identity_key.to_bytes());
    assert!(!exists.await.unwrap());
}

#[tokio::test]
async fn a_peer_signs_its_second_request_with_the_nonce_its_first_answer_brought() {
    let dir = StubPeer::start(PEER, 1).await;
    let key = [6; 32];
    let answer = Answer {
        nonce: true,
        ..Answer::status(StatusCode::NO_CONTENT)
    };
    dir.answer(Method::PUT, &home_path(&b64url(&key)), answer);
    let cell = under(&dir).await;
    announce_home(&cell.state, key).await.unwrap();
    announce_home(&cell.state, key).await.unwrap();
    assert_eq!(dir.challenges(), 1);
    let (asked, given) = (dir.asked(), dir.given());
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[0].host.as_deref(), Some(PEER));
    // The challenge's nonce, then the one the first answer brought.
    assert_eq!(asked[0].nonce.as_ref(), Some(&given[0]));
    assert_eq!(asked[1].nonce.as_ref(), Some(&given[1]));
}

#[tokio::test]
async fn an_operations_own_refusal_is_not_sent_again() {
    let (lines, _guard) = capture();
    let dir = StubPeer::start(PEER, 1).await;
    let path = home_path(&identity());
    let cell = under(&dir).await;
    let send = || {
        let body = Bytes::from_static(b"{}");
        let client = &cell.state.peer_client;
        client.send(PEER, Method::PUT, &path, HeaderMap::new(), body)
    };

    dir.answer(
        Method::PUT,
        &path,
        Answer::problem(StatusCode::FORBIDDEN, refusal::NOT_THE_DIRECTORY),
    );
    assert_eq!(send().await.unwrap().status(), StatusCode::FORBIDDEN);
    assert_eq!(dir.asked().len(), 1);
    assert!(!lines.text().contains("peer_refused"));

    // The peer refusing this cell's signature is sent once more, then is
    // this cell's 503, never the peer's 403.
    let not_a_cell = Answer::problem(StatusCode::FORBIDDEN, NOT_A_CELL);
    dir.answer(Method::PUT, &path, not_a_cell);
    assert!(matches!(send().await, Err(ApiError::Unavailable(_))));
    assert_eq!(dir.asked().len(), 3);
    assert_eq!(lines.text().matches("peer_refused").count(), 1);
}

#[tokio::test]
async fn a_former_directory_does_not_start_under_another() {
    let clock = || Clock::fixed(OffsetDateTime::from_unix_timestamp(START).unwrap());
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::open(cell_config(dir.path(), &[]), clock()).unwrap();
    let now = state.clock.unix();
    let leaf = binding_for(&state, "alice", [9; 32]);
    let taken = state.store.handle_take("alice".into(), [9; 32], leaf, now);
    taken.await.unwrap();
    drop(state);

    let peer = TestPeer::new(PEER, 1);
    let key = dir.path().join("cell.key");
    let own = ("cell.test", own_key(&key), 0, None);
    let file = PeerFile::write(&[own, peer.entry()], PEER);
    let under_peer = [
        ("FLARE_PEERS", file.setting()),
        ("FLARE_DIRECTORY", PEER.to_owned()),
        ("FLARE_CELL_KEY", key.display().to_string()),
    ];
    let reopened = AppState::open(cell_config(dir.path(), &under_peer), clock());
    let name = match reopened.err() {
        Some(StartError::Config(ConfigError::Invalid { name, .. })) => name,
        _ => panic!("a former directory started under another"),
    };
    assert_eq!(name, "FLARE_DIRECTORY");

    let never = tempfile::tempdir().unwrap();
    let fresh = AppState::open(cell_config(never.path(), &under_peer), clock());
    assert!(fresh.is_ok());
}

#[tokio::test]
async fn account_on_a_second_cell_is_announced_to_the_directory() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let keys = tempfile::tempdir().unwrap();
    let (dir_key, dir_public) = write_cell_key(keys.path());
    let (two_key, two_public) = write_cell_key(keys.path());
    let entries = [
        ("dir.test", dir_public, 0, Some(url.as_str())),
        ("two.test", two_public, 1, None),
    ];
    let file = PeerFile::write(&entries, "dir.test");
    let path = |key: std::path::PathBuf| key.display().to_string();
    let peers = ("FLARE_PEERS", file.setting());
    let own = [peers.clone(), ("FLARE_CELL_KEY", path(dir_key))];
    let directory = TestCell::start_with_settings("dir.test", &own).await;
    let second = TestCell::start_with_settings(
        "two.test",
        &[
            peers,
            ("FLARE_CELL_KEY", path(two_key)),
            ("FLARE_CELL_NUMBER", "1".to_owned()),
            ("FLARE_DIRECTORY", "dir.test".to_owned()),
        ],
    )
    .await;
    let served = axum::serve(listener, flare_server::app(directory.state.clone()));
    tokio::spawn(served.into_future());

    let client = TestClient::new_account(&second).await;
    let identity_key = client.identity.verifying_key().to_bytes();
    let home = directory.state.store.home_get(identity_key).await.unwrap();
    assert_eq!(home.as_deref(), Some("two.test"));
    assert_eq!(log_size(&directory).await, 2);
    // The second cell wrote no leaf of its own.
    let view = second.state.store.log_view(i64::MAX, None).await.unwrap();
    assert_eq!(view.size, 0);
}

#[tokio::test]
async fn single_cell_account_creation_records_its_home() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let identity_key = client.identity.verifying_key().to_bytes();
    let home = cell.state.store.home_get(identity_key).await.unwrap();
    assert_eq!(home.as_deref(), Some("cell.test"));
    let taken = take_handle(&cell, &client, "alice_home");
    assert_eq!(taken.await.status, StatusCode::OK);
    cell.advance(log::SETTLE_SECS);
    let found = get(&cell, "/v1/handles/alice_home").await;
    assert_eq!(found.json()["home"], "cell.test");
}
