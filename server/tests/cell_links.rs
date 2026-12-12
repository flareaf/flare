//! The connection between cells (docs/guidelines/cells.md C5; keys.md K1):
//! nonces a peer gives in batches and with its answers, kept from when the
//! request was sent; a peer's refusal of this cell's signature is this
//! cell's 503; what a cell signature states cannot change in transit; and a
//! forward waits for its home only within this cell's own deadline.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use flare_server::cells::directory::announce_home;
use flare_server::refusal::NOT_A_CELL;
use support::cells::{Answer, StubPeer, cell_listing, cell_listing_as};
use support::client::{b64url, random_bytes};
use support::logs::capture;
use support::peer::{CellSigning, TestPeer, home_path, sign_cell};
use support::{TestCell, TestResponse};

const PEER: &str = "peer.test";

/// A cell whose directory is `dir`, which the peers file lists.
async fn under(dir: &StubPeer) -> TestCell {
    cell_listing(&[dir.entry()], &[("FLARE_DIRECTORY", dir.host.clone())]).await
}

/// `POST /v1/cells/nonces` to `cell`, signed by `peer` at `created`, over
/// `nonce` when given.
async fn ask(cell: &TestCell, peer: &TestPeer, created: i64, nonce: Option<&str>) -> TestResponse {
    let with = CellSigning {
        keyid: peer.host,
        nonce,
        created,
    };
    let mut headers = HeaderMap::new();
    headers.insert("host", HeaderValue::from_static("cell.test"));
    let target = (&Method::POST, "https://cell.test/v1/cells/nonces");
    sign_cell(&peer.key, target, None, &with, &mut headers);
    let mut request = Request::post("/v1/cells/nonces");
    *request.headers_mut().unwrap() = headers;
    cell.send(request.body(Body::empty()).unwrap()).await
}

#[tokio::test]
async fn a_peer_gets_nonces_only_it_can_sign_with_at_its_own_rate() {
    let (peer, other) = (TestPeer::new(PEER, 1), TestPeer::new("other.test", 2));
    let cell = cell_listing_as(&[peer.entry(), other.entry()], &[], true).await;
    let now = cell.clock.unix();
    let given = ask(&cell, &peer, now, None).await;
    assert_eq!(given.status, StatusCode::CREATED);
    let nonces: Vec<String> = given.json()["nonces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|nonce| nonce.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(nonces.len(), 64);
    // The signer's: another peer cannot sign with one, the signer can.
    let path = home_path(&b64url(&random_bytes(32)));
    let get = (Method::GET, path.as_str());
    let theirs = other.call(&cell, "cell.test", get.clone(), None, &nonces[0]);
    assert_eq!(theirs.await.status, StatusCode::FORBIDDEN);
    let own = peer.call(&cell, "cell.test", get, None, &nonces[1]).await;
    assert_eq!(own.status, StatusCode::NOT_FOUND);
    // Asked over a nonce, or a minute and more away from now: refused.
    let over_nonce = ask(&cell, &peer, now, Some(&nonces[2])).await;
    assert_eq!(over_nonce.json()["detail"], NOT_A_CELL.detail);
    assert_eq!(
        ask(&cell, &peer, now - 61, None).await.status,
        StatusCode::FORBIDDEN
    );
    // `PeerNonces`: 60 at once for one peer, then 429; another peer has
    // its own bucket.
    for _ in 1..60 {
        assert_eq!(
            ask(&cell, &peer, now, None).await.status,
            StatusCode::CREATED
        );
    }
    let over = ask(&cell, &peer, now, None).await.status;
    assert_eq!(over, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        ask(&cell, &other, now, None).await.status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn what_a_cell_signature_states_cannot_change_in_transit() {
    let peer = TestPeer::new(PEER, 1);
    let cell = cell_listing(&[peer.entry()], &[]).await;
    let path = home_path(&b64url(&random_bytes(32)));
    let send = |change: Option<(&'static str, &'static str)>| {
        let (cell, peer, path) = (&cell, &peer, path.clone());
        async move {
            let nonce = support::peer::fresh(cell).await;
            let with = CellSigning {
                keyid: peer.host,
                nonce: Some(&nonce),
                created: cell.clock.unix(),
            };
            let mut headers = HeaderMap::new();
            headers.insert("host", HeaderValue::from_static("cell.test"));
            headers.insert("idempotency-key", HeaderValue::from_static("first"));
            headers.insert("authorization", HeaderValue::from_static("Bearer a"));
            let target = format!("https://cell.test{path}");
            sign_cell(
                &peer.key,
                (&Method::GET, &target),
                None,
                &with,
                &mut headers,
            );
            if let Some((name, value)) = change {
                headers.insert(name, HeaderValue::from_static(value));
            }
            let mut request = Request::get(path.as_str());
            *request.headers_mut().unwrap() = headers;
            cell.send(request.body(Body::empty()).unwrap()).await
        }
    };
    assert_eq!(send(None).await.status, StatusCode::NOT_FOUND);
    for change in [("idempotency-key", "second"), ("authorization", "Bearer b")] {
        let changed = send(Some(change)).await;
        assert_eq!(changed.status, StatusCode::FORBIDDEN, "{change:?}");
        assert_eq!(changed.json()["detail"], NOT_A_CELL.detail);
    }
    // A statement digest that is not the digest of what the request states.
    let unstated = send(Some(("flare-statement-digest", "sha-256=:AAAA:"))).await;
    assert_eq!(unstated.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn every_nonce_a_peer_gives_is_kept() {
    let dir = StubPeer::start(PEER, 1).await;
    dir.batch(20);
    let key = [3; 32];
    dir.answer(
        Method::PUT,
        &home_path(&b64url(&key)),
        Answer::status(StatusCode::NO_CONTENT),
    );
    let cell = under(&dir).await;
    for _ in 0..20 {
        announce_home(&cell.state, key).await.unwrap();
    }
    // One batch signs all twenty, each nonce once.
    assert_eq!(dir.challenges(), 1);
    let mut used: Vec<String> = dir.asked().into_iter().filter_map(|a| a.nonce).collect();
    used.sort();
    used.dedup();
    assert_eq!(used.len(), 20);
}

#[tokio::test]
async fn a_kept_nonce_is_timed_from_when_its_request_was_sent() {
    let dir = StubPeer::start(PEER, 1).await;
    let key = [4; 32];
    let slow = Answer {
        nonce: true,
        delay: Some(Duration::from_millis(500)),
        ..Answer::status(StatusCode::NO_CONTENT)
    };
    dir.answer(Method::PUT, &home_path(&b64url(&key)), slow);
    let cell = under(&dir).await;
    // The first request takes 100 seconds on the cell's clock.
    let state = cell.state.clone();
    let first = tokio::spawn(async move { announce_home(&state, key).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    cell.advance(100);
    first.await.unwrap().unwrap();
    // 250 seconds after it was sent, 150 after its answer: the nonce it
    // brought is too old, so a new batch signs the next.
    cell.advance(150);
    announce_home(&cell.state, key).await.unwrap();
    assert_eq!(dir.challenges(), 2);
    let (asked, given) = (dir.asked(), dir.given());
    assert_eq!(asked[1].nonce.as_ref(), Some(&given[2]));
}

#[tokio::test]
async fn a_peers_refusal_of_this_cell_is_a_503_to_the_client() {
    let (lines, _guard) = capture();
    let peer = StubPeer::start(PEER, 1).await;
    let path = format!("/v1/blobs/{}@{PEER}", "a".repeat(26));
    let refused = Answer::problem(StatusCode::FORBIDDEN, NOT_A_CELL);
    peer.answer(Method::GET, &path, refused);
    let cell = cell_listing(&[peer.entry()], &[]).await;
    let read = Request::get(path.as_str()).body(Body::empty()).unwrap();
    let read = cell.send(read).await;
    assert_eq!(read.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(peer.asked().len(), 2);
    assert_eq!(lines.text().matches("peer_refused").count(), 1);
}

#[tokio::test]
async fn a_slow_body_and_a_silent_home_is_503_not_408() {
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", silent.local_addr().unwrap());
    let held = tokio::spawn(async move {
        let mut kept = Vec::new();
        while let Ok((socket, _)) = silent.accept().await {
            kept.push(socket);
        }
    });
    let home = TestPeer::new(PEER, 1);
    let entry = (PEER, home.entry().1, 1, Some(url.as_str()));
    let cell = cell_listing(&[entry], &[]).await;
    // The body takes 20 of the cell's 30 seconds to arrive.
    let (pieces, body) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(2);
    let writer = tokio::spawn(async move {
        pieces
            .send(Ok(Bytes::from_static(b"{\"ciphertext\":")))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(20)).await;
        pieces.send(Ok(Bytes::from_static(b"\"\"}"))).await.unwrap();
    });
    let slow = tokio_stream::wrappers::ReceiverStream::new(body);
    let path = format!("/v1/groups/{}@{PEER}/messages", "a".repeat(26));
    let send = Request::post(path.as_str())
        .header("content-type", "application/json")
        .body(Body::from_stream(slow))
        .unwrap();
    let started = Instant::now();
    let answer = cell.send(send).await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(started.elapsed() < Duration::from_secs(30));
    writer.await.unwrap();
    held.abort();
}
