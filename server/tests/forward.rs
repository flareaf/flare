//! The forwarding layer itself: what it forwards and what it leaves alone (docs/guidelines/cells.md C2, C7, C8; decision 33).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::MAX_BODY;
use flare_server::cells::forward::ROUTES;
use flare_server::keylog::log::SETTLE_SECS;
use flare_server::ratelimit::Class;
use serde_json::json;
use support::agent::{TestHost, find, wait};
use support::client::{Signing, TestClient, b64url, random_bytes};
use support::group::TestGroup;
use support::keylog::take_handle;
use support::server::TestServer;
use support::stream::open;
use support::{TestCell, TestResponse};
use utoipa::openapi::path::PathItem;

fn operation(item: &PathItem, method: &Method) -> bool {
    let found = match *method {
        Method::GET => &item.get,
        Method::PUT => &item.put,
        Method::POST => &item.post,
        Method::DELETE => &item.delete,
        Method::HEAD => &item.head,
        Method::PATCH => &item.patch,
        _ => return false,
    };
    found.is_some()
}

#[tokio::test]
async fn every_row_of_routes_is_an_operation() {
    let (_, document) = flare_server::api::delivery();
    for row in ROUTES {
        let item = document.paths.paths.get(row.path);
        let item = item.unwrap_or_else(|| panic!("{} is no path", row.path));
        assert!(operation(item, &row.method), "{} {}", row.method, row.path);
    }
}

fn message(group_id: &str, bearer: &str, bytes: Vec<u8>) -> Request<Body> {
    let request = Request::post(format!("/v1/groups/{group_id}/messages"))
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .header(header::CONTENT_TYPE, "message/mls")
        .header("idempotency-key", b64url(&random_bytes(12)));
    request.body(Body::from(bytes)).unwrap()
}

#[tokio::test]
async fn unknown_host_is_404() {
    let server = TestServer::start_pair().await;
    let group_id = "aaaaaaaaaaaaaaaaaaaaaaaaaa@elsewhere.test";
    let sent = server.cells[0]
        .send(message(group_id, "x", b"hi".to_vec()))
        .await;
    assert_eq!(sent.status, StatusCode::NOT_FOUND);
    server.stop().await;
}

#[tokio::test]
async fn unknown_path_is_404_with_peers() {
    let server = TestServer::start_pair().await;
    let single = TestCell::start().await;
    let nowhere = || Request::get("/v1/nowhere").body(Body::empty()).unwrap();
    let with_peers = server.cells[0].send(nowhere()).await;
    let alone = single.send(nowhere()).await;
    assert_eq!(with_peers.status, StatusCode::NOT_FOUND);
    assert_eq!(with_peers.json(), alone.json());
    server.stop().await;
}

#[tokio::test]
async fn uncovered_body_is_not_forwarded() {
    let server = TestServer::start_pair().await;
    let host = TestHost::new();
    let (id, _code) = host.open(&server.cells[0]).await;
    let device = TestClient::new_account(&server.cells[1]).await;
    let path = format!("/v1/pairings/{id}/answer");
    let body = serde_json::to_vec(&json!({"answer": b64url(&random_bytes(64))})).unwrap();
    let uncovered = |cell: &TestCell, nonce: &str, length: bool| {
        let with = Signing {
            keyid: device.id(),
            nonce,
            created: cell.clock.unix(),
        };
        let mut request = device.request(cell, Method::PUT, &path, None, &with);
        let headers = request.headers_mut();
        headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        if length {
            headers.insert(header::CONTENT_LENGTH, body.len().into());
        }
        *request.body_mut() = Body::from(body.clone());
        request
    };
    // Its length says it has a body its signature does not cover.
    let nonce = device.nonce(&server.cells[1]).await;
    let refused = server.cells[1]
        .send(uncovered(&server.cells[1], &nonce, true))
        .await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    // Without one, as over HTTP/2: the body is dropped here, and the home
    // answers the empty body it gets.
    let nonce = device.nonce(&server.cells[1]).await;
    let sent = server.cells[1]
        .send(uncovered(&server.cells[1], &nonce, false))
        .await;
    let local = TestClient::new_account(&server.cells[0]).await;
    let nonce = local.nonce(&server.cells[0]).await;
    let with = Signing {
        keyid: local.id(),
        nonce: &nonce,
        created: server.cells[0].clock.unix(),
    };
    let mut empty = local.request(&server.cells[0], Method::PUT, &path, None, &with);
    let json = "application/json".parse().unwrap();
    empty.headers_mut().insert(header::CONTENT_TYPE, json);
    let at_home = server.cells[0].send(empty).await;
    assert!(sent.status.is_client_error(), "{}", sent.status);
    assert_eq!(sent.status, at_home.status);
    let row = server.cells[0]
        .state
        .store
        .pairing_get(id.parse().unwrap())
        .await;
    assert!(row.unwrap().unwrap().answer.is_none());
    server.stop().await;
}

fn commit_of(group: &TestGroup, commit_bytes: usize) -> Request<Body> {
    let body = json!({
        "epoch": group.epoch,
        "commit": b64url(&random_bytes(commit_bytes)),
        "welcomes": [],
        "removed": [],
        "next_delivery_token_hash": b64url(&random_bytes(32)),
    });
    group.commit_request(&b64url(&random_bytes(12)), &body)
}

#[tokio::test]
async fn oversize_forward_is_413() {
    let server = TestServer::start_pair().await;
    let creator = TestClient::new_account(&server.cells[0]).await;
    let mut group = TestGroup::create(&server.cells[0], &creator).await;
    let refused = server.cells[1].send(commit_of(&group, MAX_BODY)).await;
    assert_eq!(refused.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(refused.json()["detail"], "body");
    // The home is still at epoch 0.
    let committed = group.commit(&server.cells[0], Vec::new(), &[]).await;
    assert_eq!(committed.status, StatusCode::OK);
    server.stop().await;
}

#[tokio::test]
async fn a_forwarded_body_is_capped_by_its_route_before_it_is_sent() {
    let server = TestServer::start_pair().await;
    let creator = TestClient::new_account(&server.cells[0]).await;
    let group = TestGroup::create(&server.cells[0], &creator).await;
    // About 1.5 MiB of JSON: under the body limit, over the commit's. The
    // home refuses it in its own words; the forwarding cell never sends it.
    let large = 1_150_000;
    let through = server.cells[1].send(commit_of(&group, large)).await;
    let at_home = server.cells[0].send(commit_of(&group, large)).await;
    assert_eq!(at_home.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_ne!(at_home.json()["detail"], "body");
    assert_eq!(through.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(through.json()["detail"], "body");
    // A message over `FLARE_MAX_MESSAGE_BYTES`, far under the body limit.
    let bytes = vec![7; server.cells[1].state.config.max_message_bytes + 1];
    let sent = server.cells[1]
        .send(message(&group.group_id, &group.bearer(), bytes))
        .await;
    assert_eq!(sent.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(sent.json()["detail"], "body");
    // A commit under its cap crosses and is taken.
    let fits = server.cells[1].send(commit_of(&group, 600_000)).await;
    assert_eq!(fits.status, StatusCode::OK);
    server.stop().await;
}

#[tokio::test]
async fn a_forwarded_request_takes_one_unit_of_the_device_limit() {
    let server = TestServer::start_pair_limited().await;
    let alice = TestClient::new_account(&server.cells[0]).await;
    let bob = TestClient::new_account(&server.cells[1]).await;
    let take = take_handle(&server.cells[1], &bob, "bob");
    assert_eq!(take.await.status, StatusCode::OK);
    server.advance(SETTLE_SECS);
    let home = &server.cells[0];
    for _ in 0..118 {
        let spent = home
            .state
            .limiter
            .check(Class::DeviceRequests, alice.id(), home.clock.now());
        spent.unwrap();
    }
    let body = || json!({"handle": "bob", "sealed": b64url(&random_bytes(512))});
    let ask = || alice.signed(home, Method::POST, "/v1/requests", Some(body()));
    assert_eq!(ask().await.status, StatusCode::ACCEPTED);
    assert_eq!(ask().await.status, StatusCode::ACCEPTED);
    assert_eq!(ask().await.status, StatusCode::TOO_MANY_REQUESTS);
    server.stop().await;
}

async fn find_from(cell: &TestCell, client: &TestClient, address: &str) -> TestResponse {
    let nonce = client.nonce(cell).await;
    let with = Signing {
        keyid: client.id(),
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let path = "/v1/pairings/codes/0999";
    let mut request = client.request(cell, Method::GET, path, None, &with);
    let forwarded = address.parse().unwrap();
    request.headers_mut().insert("x-forwarded-for", forwarded);
    cell.send(request).await
}

#[tokio::test]
async fn pairing_finds_through_another_cell_count_per_client_network_and_per_cell() {
    let server = TestServer::start_pair_limited().await;
    let mut accounts = Vec::new();
    for _ in 0..12 {
        // Account creation is limited per network too: a minute refills it.
        server.advance(60);
        accounts.push(TestClient::new_account(&server.cells[1]).await);
    }
    let via = &server.cells[1];
    for (n, account) in accounts[..11].iter().enumerate() {
        let found = find_from(via, account, "203.0.113.7").await;
        let wanted = if n < 10 {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::TOO_MANY_REQUESTS
        };
        assert_eq!(found.status, wanted, "lookup {n}");
    }
    // Another account on another network passes both cells' buckets: the
    // network's own and the forwarding cell's, which is sized for a cell.
    let other = find_from(via, &accounts[11], "198.51.100.7").await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);
    assert_eq!(
        find(via, &accounts[11], "7123").await.status,
        StatusCode::NOT_FOUND
    );
    server.stop().await;
}

#[tokio::test]
async fn held_forward_ends_when_the_cell_stops() {
    let server = TestServer::start_pair().await;
    let host = TestHost::new();
    let (id, _code) = host.open(&server.cells[1]).await;
    let held = wait(&server.cells[0], &id, Some("waiting"), None, Some(25));
    let stop = async {
        // Until the pairing's cell holds the forwarded wait.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !server.cells[1].state.pairings.is_open(&id) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the wait never arrived"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        server.cells[0].state.closing.begin();
    };
    let started = std::time::Instant::now();
    let (answer, ()) = tokio::join!(held, stop);
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(started.elapsed() < Duration::from_secs(10));
    server.stop().await;
}

#[tokio::test]
async fn the_stream_is_not_forwarded() {
    let server = TestServer::start_pair().await;
    let there = TestClient::new_account(&server.cells[1]).await;
    let read = open(&server.cells[1], &there, "?follow=false").await;
    assert_eq!(read.status(), StatusCode::OK);
    let elsewhere = TestClient::new_account(&server.cells[0]).await;
    let read = open(&server.cells[1], &elsewhere, "?follow=false").await;
    assert_eq!(read.status(), StatusCode::UNAUTHORIZED);
    server.stop().await;
}

#[tokio::test]
async fn single_cell_passes_through() {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let group = TestGroup::create(&cell, &creator).await;
    let foreign = TestGroup {
        group_id: group.group_id.replace("@cell.test", "@other.test"),
        ..group
    };
    let committed = cell.send(commit_of(&foreign, 48)).await;
    assert_eq!(committed.status, StatusCode::NOT_FOUND);
    let sent = cell
        .send(message(
            &foreign.group_id,
            &foreign.bearer(),
            b"hi".to_vec(),
        ))
        .await;
    assert_eq!(sent.status, StatusCode::NOT_FOUND);
    assert_eq!(sent.json()["detail"], "group");
}
