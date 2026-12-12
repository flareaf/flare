//! The outbox's loop against a peer the test plays (docs/guidelines/cells.md
//! C9, C10; observability.md O5, O6): a row leaves on a 202, is retried for
//! anything else, is set aside only after an hour of answers that cannot
//! succeed, and is swept at the mailbox's time. One peer never holds back
//! another, and a late outbox is named by the monitor without a 503.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use ed25519_dalek::SigningKey;
use flare_server::cells::handoff::{self, drain_once, retry_at};
use flare_server::config::ConfigError;
use flare_server::refusal;
use flare_server::state::{AppState, Clock, StartError};
use serde_json::{Value, json};
use support::cells::{Answer, Asked, StubPeer, cell_config, cell_listing};
use support::client::{TestClient, random_bytes};
use support::group::{TestGroup, welcome};
use support::logs::capture;
use support::port::Reserved;
use support::server::{db, message, outbox};
use support::{START, TestCell, TestResponse, key_package_ref};
use time::OffsetDateTime;

const PEER: &str = "c2.test";
const PATH: &str = "/v1/cells/handoffs";

fn new_key() -> SigningKey {
    SigningKey::from_bytes(&random_bytes(32).try_into().unwrap())
}

/// A port nothing listens on, held: a peer that is away.
async fn away() -> Reserved {
    Reserved::new().await
}

/// How many of `cell`'s members at `PEER` left.
fn left(cell: &TestCell) -> i64 {
    let sql = "SELECT COUNT(*) FROM group_members WHERE cell_host = ?1 AND left_at IS NOT NULL";
    db(cell).query_row(sql, [PEER], |row| row.get(0)).unwrap()
}

/// `cell.test` listing `PEER` with `key` at `addr`.
async fn cell_with_peer(key: &SigningKey, away: &Reserved) -> TestCell {
    let url = format!("http://{}", away.addr());
    let entry = (PEER, key.verifying_key().to_bytes(), 1, Some(url.as_str()));
    cell_listing(&[entry], &[]).await
}

/// A stub `PEER` that accepts every hand-off, and a cell that lists it.
async fn cell_and_stub() -> (TestCell, StubPeer) {
    let stub = StubPeer::start(PEER, 1).await;
    stub.answer(Method::POST, PATH, Answer::accepted());
    let cell = cell_listing(&[stub.entry()], &[]).await;
    (cell, stub)
}

/// A group on `cell` whose welcome names a reference at each of `hosts`
/// (one row for each), then `sends` messages (one row each for each host).
async fn rows(cell: &TestCell, hosts: &[&str], sends: usize) -> TestGroup {
    let ana = TestClient::new_account(cell).await;
    let mut group = TestGroup::create(cell, &ana).await;
    let refs: Vec<String> = hosts
        .iter()
        .map(|host| key_package_ref(&random_bytes(64), host))
        .collect();
    let committed = group.commit(cell, vec![welcome(&refs, b"w")], &[]).await;
    assert_eq!(committed.status, StatusCode::OK, "{:?}", committed.body);
    for i in 0..sends {
        let sent = cell
            .send(message(&group, &[u8::try_from(i).unwrap()]))
            .await;
        assert_eq!(sent.status, StatusCode::ACCEPTED);
    }
    group
}

async fn drain(cell: &TestCell) -> u64 {
    drain_once(&cell.state).await.unwrap()
}

/// The keys of the hand-offs the stub accepted, in order.
fn accepted(stub: &StubPeer) -> Vec<String> {
    let asked = stub.asked().into_iter();
    let taken = asked.filter(|asked: &Asked| asked.status == StatusCode::ACCEPTED);
    taken.map(|asked| asked.key.unwrap()).collect()
}

fn keys(cell: &TestCell) -> Vec<String> {
    outbox(cell).into_iter().map(|row| row.key).collect()
}

/// Drains every five minutes of the cell's clock for `secs`; none delivers.
async fn drains_for(cell: &TestCell, secs: i64) {
    for _ in 0..secs / 300 {
        cell.advance(300);
        assert_eq!(drain(cell).await, 0);
    }
}

async fn monitor(cell: &TestCell) -> TestResponse {
    cell.send(Request::get("/v1/monitor").body(Body::empty()).unwrap())
        .await
}

#[test]
fn retry_backs_off_to_five_minutes() {
    let waits: Vec<i64> = [0, 1, 2, 3, 8, 9, 63, 64, 10_000]
        .into_iter()
        .map(|attempts| retry_at(attempts, 1000) - 1000)
        .collect();
    assert_eq!(waits, [1, 2, 4, 8, 256, 300, 300, 300, 300]);
}

#[tokio::test]
async fn a_refused_head_is_set_aside_after_an_hour_and_the_next_row_lands() {
    let (lines, _guard) = capture();
    for status in [422, 413] {
        let (cell, stub) = cell_and_stub().await;
        tracing::callsite::rebuild_interest_cache();
        rows(&cell, &[PEER], 1).await;
        let (head, next) = (keys(&cell)[0].clone(), keys(&cell)[1].clone());
        stub.answer_key(&head, Answer::status(StatusCode::from_u16(status).unwrap()));
        assert_eq!(drain(&cell).await, 0);
        // Fifty-nine minutes of refusals keep it, and the row behind it.
        drains_for(&cell, 55 * 60).await;
        cell.advance(4 * 60);
        assert_eq!(drain(&cell).await, 0);
        assert_eq!(keys(&cell), [head.clone(), next.clone()]);
        cell.advance(60);
        assert_eq!(drain(&cell).await, 1, "{status}");
        assert!(outbox(&cell).is_empty());
        assert_eq!(accepted(&stub), [next]);
        // The head was the welcome: no welcome reached its member.
        assert_eq!(left(&cell), 1);
    }
    let text = lines.text();
    let aside: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["code"] == "handoff_set_aside")
        .collect();
    assert_eq!(aside.len(), 2);
    for line in &aside {
        assert_eq!(line["cell"], PEER);
        assert!(line["attempt"].as_u64().unwrap() > 1);
        let fields: Vec<&String> = line.as_object().unwrap().keys().collect();
        let known = ["ts", "level", "message", "code", "cell", "attempt"];
        assert!(
            fields.iter().all(|field| known.contains(&field.as_str())),
            "{line}"
        );
    }
}

#[tokio::test]
async fn a_peer_that_is_down_for_an_hour_loses_nothing() {
    let (key, addr) = (new_key(), away().await);
    let cell = cell_with_peer(&key, &addr).await;
    rows(&cell, &[PEER], 2).await;
    let kept = keys(&cell);
    assert_eq!(drain(&cell).await, 0);
    drains_for(&cell, 2 * 3600).await;
    assert_eq!(keys(&cell), kept);
    let stub = StubPeer::start_with(PEER, 1, key, addr.listen().await);
    stub.answer(Method::POST, PATH, Answer::accepted());
    cell.advance(300);
    assert_eq!(drain(&cell).await, 3);
    assert_eq!(accepted(&stub), kept);
}

#[tokio::test]
async fn a_403_a_5xx_a_400_or_a_404_never_sets_a_row_aside() {
    let (cell, stub) = cell_and_stub().await;
    rows(&cell, &[PEER], 0).await;
    let refused = Answer::problem(StatusCode::FORBIDDEN, refusal::HANDOFF_GROUP_NOT_OF_SIGNER);
    stub.answer(Method::POST, PATH, refused);
    assert_eq!(drain(&cell).await, 0);
    drains_for(&cell, 2 * 3600).await;
    // A peer of another version may lack the route or a field for longer
    // than an hour: only `cell_handoff`'s own refusals set a row aside.
    for status in [503, 400, 404] {
        let status = StatusCode::from_u16(status).unwrap();
        stub.answer(Method::POST, PATH, Answer::status(status));
        drains_for(&cell, 2 * 3600).await;
    }
    assert_eq!(outbox(&cell).len(), 1);
    stub.answer(Method::POST, PATH, Answer::accepted());
    cell.advance(300);
    assert_eq!(drain(&cell).await, 1);
    assert!(outbox(&cell).is_empty());
}

#[tokio::test]
async fn the_hour_starts_again_after_another_answer() {
    let (cell, stub) = cell_and_stub().await;
    rows(&cell, &[PEER], 0).await;
    let for_good = || Answer::status(StatusCode::UNPROCESSABLE_ENTITY);
    stub.answer(Method::POST, PATH, for_good());
    assert_eq!(drain(&cell).await, 0);
    drains_for(&cell, 50 * 60).await;
    stub.answer(
        Method::POST,
        PATH,
        Answer::status(StatusCode::SERVICE_UNAVAILABLE),
    );
    drains_for(&cell, 300).await;
    stub.answer(Method::POST, PATH, for_good());
    drains_for(&cell, 300).await;
    drains_for(&cell, 50 * 60).await;
    assert_eq!(outbox(&cell).len(), 1);
    cell.advance(600);
    assert_eq!(drain(&cell).await, 0);
    assert!(outbox(&cell).is_empty());
}

#[tokio::test]
async fn a_peer_that_does_not_answer_holds_back_no_other_peer() {
    // A listener that takes connections and never answers.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_addr = silent.local_addr().unwrap().to_string();
    let held = tokio::spawn(async move {
        let mut kept = Vec::new();
        while let Ok((socket, _)) = silent.accept().await {
            kept.push(socket);
        }
    });
    let stub = StubPeer::start("c3.test", 2).await;
    stub.answer(Method::POST, PATH, Answer::accepted());
    let quiet = new_key();
    let silent_url = format!("http://{silent_addr}");
    let entries = [
        (
            PEER,
            quiet.verifying_key().to_bytes(),
            1,
            Some(silent_url.as_str()),
        ),
        stub.entry(),
    ];
    let cell = cell_listing(&entries, &[]).await;
    rows(&cell, &[PEER, "c3.test"], 0).await;
    let state = cell.state.clone();
    let pass = tokio::spawn(async move { drain_once(&state).await });
    let hosts = || -> Vec<String> { outbox(&cell).into_iter().map(|row| row.peer_host).collect() };
    let delivered = tokio::time::timeout(Duration::from_secs(10), async {
        while hosts() != [PEER] {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    delivered
        .await
        .expect("the other peer's row within seconds");
    assert!(!pass.is_finished());
    pass.abort();
    held.abort();
    assert_eq!(accepted(&stub).len(), 1);
}

#[tokio::test]
async fn rows_for_a_host_that_left_the_peers_file_are_set_aside_at_start() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name).display().to_string();
    let files = [
        ("FLARE_DB", at("flare.db")),
        ("FLARE_CELL_KEY", at("cell.key")),
        ("FLARE_UPLOAD_DIR", at("uploads")),
        ("FLARE_BLOBS", format!("file://{}", at("blobs"))),
    ];
    let listed = (PEER, new_key().verifying_key().to_bytes(), 1, None);
    let first = cell_listing(&[listed], &files).await;
    rows(&first, &[PEER], 2).await;
    assert_eq!(outbox(&first).len(), 3);
    drop(first);
    let (lines, _guard) = capture();
    tracing::callsite::rebuild_interest_cache();
    let other = ("c3.test", new_key().verifying_key().to_bytes(), 2, None);
    let again = cell_listing(&[other], &files).await;
    assert!(outbox(&again).is_empty());
    let text = lines.text();
    let aside: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["code"] == "handoff_set_aside")
        .collect();
    assert_eq!(aside.len(), 1);
    assert_eq!(
        (&aside[0]["cell"], &aside[0]["count"]),
        (&json!(PEER), &json!(3))
    );
    // Its member of this cell's group left it: nothing is written for it
    // again, and the group can end.
    assert_eq!(left(&again), 1);
}

#[tokio::test]
async fn rows_older_than_the_mailbox_ttl_are_swept() {
    let away = away().await;
    let cell = cell_with_peer(&new_key(), &away).await;
    rows(&cell, &[PEER], 1).await;
    cell.advance(29 * 86_400);
    flare_server::sweeper::run_once(&cell.state).await;
    assert_eq!(outbox(&cell).len(), 2);
    cell.advance(2 * 86_400);
    flare_server::sweeper::run_once(&cell.state).await;
    assert!(outbox(&cell).is_empty());
}

#[tokio::test]
async fn the_loop_ends_when_the_server_stops() {
    let away = away().await;
    let cell = cell_with_peer(&new_key(), &away).await;
    let running = tokio::spawn(handoff::run(cell.state.clone()));
    handoff::kick(&cell.state);
    cell.state.closing.begin();
    let ended = tokio::time::timeout(Duration::from_secs(5), running).await;
    ended.expect("the loop returns").unwrap();
}

#[tokio::test]
async fn several_cells_refuse_a_handshake_limit_over_one_hand_off() {
    let peer = (PEER, new_key().verifying_key().to_bytes(), 1, None);
    let keys = tempfile::tempdir().unwrap();
    let (key, public) = support::cells::write_cell_key(keys.path());
    let own = ("cell.test", public, 0, None);
    let file = support::cells::PeerFile::write(&[own, peer], "cell.test");
    let open = |peers: bool, limit: &str| {
        let dir = tempfile::tempdir().unwrap();
        let mut extra = vec![
            ("FLARE_MAX_HANDSHAKE_BYTES", limit.to_owned()),
            ("FLARE_CELL_KEY", key.display().to_string()),
        ];
        if peers {
            extra.push(("FLARE_PEERS", file.setting()));
        }
        let at = OffsetDateTime::from_unix_timestamp(START).unwrap();
        let opened = AppState::open(cell_config(dir.path(), &extra), Clock::fixed(at));
        opened.map(drop)
    };
    let refused = open(true, "1572097");
    assert!(matches!(
        refused,
        Err(StartError::Config(ConfigError::Invalid {
            name: "FLARE_MAX_HANDSHAKE_BYTES",
            reason: "must be at most 1572096 on a server with several cells",
        }))
    ));
    assert!(open(true, "1572096").is_ok());
    assert!(open(false, "1572097").is_ok());
}

#[tokio::test]
async fn the_monitor_names_a_late_outbox_and_stays_200() {
    let (key, addr) = (new_key(), away().await);
    let cell = cell_with_peer(&key, &addr).await;
    rows(&cell, &[PEER], 0).await;
    cell.advance(9 * 60);
    let early = monitor(&cell).await;
    assert_eq!(
        (early.status, early.json()),
        (StatusCode::OK, json!({"status": "ok"}))
    );
    cell.advance(2 * 60);
    let late = monitor(&cell).await;
    assert_eq!(late.status, StatusCode::OK);
    assert_eq!(late.json(), json!({"status": "ok", "degraded": ["outbox"]}));
    let stub = StubPeer::start_with(PEER, 1, key, addr.listen().await);
    stub.answer(Method::POST, PATH, Answer::accepted());
    assert_eq!(drain(&cell).await, 1);
    assert_eq!(monitor(&cell).await.json(), json!({"status": "ok"}));
    std::fs::remove_file(&cell.state.config.db).unwrap();
    let down = monitor(&cell).await;
    assert_eq!(down.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(down.json()["detail"], "storage");
}
