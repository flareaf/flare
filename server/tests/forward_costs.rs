//! What a forward costs and what it says: the forwarding cell's charges, the home's buckets per forwarding cell, and the device a forward never states (docs/guidelines/cells.md C7, C8; docs/guidelines/delivery.md D9; ARCHITECTURE.md §7).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use flare_server::address::{DeviceId, PairingId};
use flare_server::keylog::log::SETTLE_SECS;
use flare_server::ratelimit::{Class, burst};
use serde_json::json;
use support::agent::TestHost;
use support::client::{Signing, TestClient, b64url, random_bytes};
use support::group::{TestGroup, mailbox};
use support::keylog::take_handle;
use support::server::TestServer;
use support::{TestCell, TestResponse};

const FORWARDED_BY: &str = "flare-forwarded-by";
const AUTHENTICATED: &str = "flare-authenticated";
const NETWORK: &str = "flare-network";
/// The host of `cells[1]`, as it states itself when it forwards.
const BY: &str = "c2.test";

fn with(mut request: Request<Body>, headers: &[(&'static str, String)]) -> Request<Body> {
    for (name, value) in headers {
        request.headers_mut().insert(*name, value.parse().unwrap());
    }
    request
}

/// What `cells[1]` states when it forwards: itself and a network nobody
/// used before.
fn forwarded() -> Vec<(&'static str, String)> {
    vec![
        (FORWARDED_BY, BY.to_owned()),
        (NETWORK, b64url(&random_bytes(32))),
    ]
}

fn message(group: &TestGroup) -> Request<Body> {
    let request = Request::post(format!("/v1/groups/{}/messages", group.group_id))
        .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
        .header(header::CONTENT_TYPE, "message/mls")
        .header("idempotency-key", b64url(&random_bytes(12)));
    request.body(Body::from(b"hello".to_vec())).unwrap()
}

async fn count(cell: &TestCell, client: &TestClient, kind: &str) -> usize {
    let lines = mailbox(cell, client).await;
    lines.iter().filter(|line| line["kind"] == kind).count()
}

/// Spends what is left of `key`'s bucket of `class` on `cell` after `used`
/// tokens, and checks it is empty then: `used` is what was charged to it.
fn spent(cell: &TestCell, class: Class, key: &str, used: u32) {
    let now = cell.clock.now();
    for n in used..burst(class) {
        let left = cell.state.limiter.check(class, key, now);
        assert!(left.is_ok(), "{class:?} {key}: token {n}");
    }
    assert!(cell.state.limiter.check(class, key, now).is_err());
}

async fn signed_with_nonce(
    cell: &TestCell,
    client: &TestClient,
    nonce: &str,
    method: Method,
    path: &str,
    body: Option<&[u8]>,
) -> Request<Body> {
    let with = Signing {
        keyid: client.id(),
        nonce,
        created: cell.clock.unix(),
    };
    client.request(cell, method, path, body, &with)
}

#[tokio::test]
async fn a_forward_is_charged_to_the_client_network_on_the_forwarding_cell() {
    let server = TestServer::start_pair_limited().await;
    let creator = TestClient::new_account(&server.cells[0]).await;
    let group = TestGroup::create(&server.cells[0], &creator).await;
    let via = &server.cells[1];
    let from =
        |request: Request<Body>| with(request, &[("x-forwarded-for", "203.0.113.9".to_owned())]);
    let key = via
        .state
        .limiter
        .network_key(from(message(&group)).headers(), None);
    for _ in 0..burst(Class::Forward) {
        via.state
            .limiter
            .check(Class::Forward, &key, via.clock.now())
            .unwrap();
    }
    let refused = via.send(from(message(&group))).await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(count(&server.cells[0], &creator, "message").await, 0);
    // Another network of the same cell is not held back.
    let other = with(
        message(&group),
        &[("x-forwarded-for", "198.51.100.9".to_owned())],
    );
    assert_eq!(via.send(other).await.status, StatusCode::ACCEPTED);
    assert_eq!(count(&server.cells[0], &creator, "message").await, 1);
    server.stop().await;
}

#[tokio::test]
async fn a_forwarded_pairing_find_is_charged_on_the_real_account_and_network() {
    let server = TestServer::start_pair_limited().await;
    let via = &server.cells[1];
    let seeker = TestClient::new_account(via).await;
    let nonce = seeker.nonce(via).await;
    let path = "/v1/pairings/codes/0999";
    let mut find = signed_with_nonce(via, &seeker, &nonce, Method::GET, path, None).await;
    let address = "203.0.113.11".parse().unwrap();
    find.headers_mut().insert("x-forwarded-for", address);
    let network = via.state.limiter.network_key(find.headers(), None);
    assert_eq!(via.send(find).await.status, StatusCode::NOT_FOUND);
    let account = b64url(seeker.identity.verifying_key().as_bytes());
    spent(via, Class::PairingFind, &account, 1);
    spent(via, Class::PairingFind, &format!("{network}#find"), 1);
    // The home has one bucket for every lookup the forwarding cell sends.
    spent(&server.cells[0], Class::CellPairingFind, BY, 1);
    server.stop().await;
}

#[tokio::test]
async fn the_homes_buckets_per_forwarding_cell_bind_whatever_it_states() {
    let server = TestServer::start_pair_limited().await;
    let home = &server.cells[0];
    let find = || {
        let request = Request::get("/v1/pairings/codes/0999").body(Body::empty());
        with(request.unwrap(), &forwarded())
    };
    for n in 0..burst(Class::CellPairingFind) {
        let found = home.send(server.sign_as(1, 0, find()).await).await;
        assert_eq!(found.status, StatusCode::NOT_FOUND, "lookup {n}");
    }
    let refused = home.send(server.sign_as(1, 0, find()).await).await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
    // Requests to connect: what is left of the forwarding cell's bucket is
    // spent, and a request from a network never seen is still refused.
    for _ in 0..burst(Class::CellConnectRequest) {
        let now = home.clock.now();
        let left = home.state.limiter.check(Class::CellConnectRequest, BY, now);
        left.unwrap();
    }
    let body = json!({"handle": "nobody", "sealed": b64url(&random_bytes(512))});
    let ask = Request::post("/v1/requests")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let ask = server.sign_as(1, 0, with(ask, &forwarded())).await;
    assert_eq!(home.send(ask).await.status, StatusCode::TOO_MANY_REQUESTS);
    server.stop().await;
}

#[tokio::test]
async fn a_signed_message_crosses_with_no_device_statement() {
    let server = TestServer::start_pair().await;
    let creator = TestClient::new_account(&server.cells[0]).await;
    let group = TestGroup::create(&server.cells[0], &creator).await;
    let via = &server.cells[1];
    let sender = TestClient::new_account(via).await;
    let nonce = sender.nonce(via).await;
    let path = format!("/v1/groups/{}/messages", group.group_id);
    let mut sent = signed_with_nonce(via, &sender, &nonce, Method::POST, &path, Some(b"hi")).await;
    let headers: &mut HeaderMap = sent.headers_mut();
    headers.insert(header::CONTENT_TYPE, "message/mls".parse().unwrap());
    let bearer = format!("Bearer {}", group.bearer()).parse().unwrap();
    headers.insert(header::AUTHORIZATION, bearer);
    headers.insert(
        "idempotency-key",
        b64url(&random_bytes(12)).parse().unwrap(),
    );
    // A home that is told a device on this route refuses the request: it
    // is taken, so none was stated.
    assert_eq!(via.send(sent).await.status, StatusCode::ACCEPTED);
    assert_eq!(count(&server.cells[0], &creator, "message").await, 1);
    // The signature was not even read: its nonce is still unspent.
    let listed = signed_with_nonce(via, &sender, &nonce, Method::GET, "/v1/agents", None).await;
    assert_eq!(via.send(listed).await.status, StatusCode::OK);
    server.stop().await;
}

async fn stated(server: &TestServer, request: Request<Body>, statement: String) -> TestResponse {
    let mut headers = forwarded();
    headers.push((AUTHENTICATED, statement));
    let request = server.sign_as(1, 0, with(request, &headers)).await;
    server.cells[0].send(request).await
}

#[tokio::test]
async fn a_home_refuses_a_device_on_a_route_that_states_none() {
    let server = TestServer::start_pair().await;
    let creator = TestClient::new_account(&server.cells[0]).await;
    let group = TestGroup::create(&server.cells[0], &creator).await;
    let device = DeviceId::new(BY).unwrap().to_string();
    let commit = json!({
        "epoch": group.epoch,
        "commit": b64url(&random_bytes(48)),
        "welcomes": [],
        "removed": [],
        "next_delivery_token_hash": b64url(&random_bytes(32)),
    });
    let blob = Request::post("/v1/blobs")
        .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
        .header("flare-group", &group.group_id)
        .header("upload-length", "16")
        .body(Body::empty())
        .unwrap();
    let claim = Request::post("/v1/key-packages/claim")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", creator.invite(&server.cells[0]).await),
        )
        .body(Body::empty())
        .unwrap();
    let requests = [
        message(&group),
        group.commit_request(&b64url(&random_bytes(12)), &commit),
        blob,
        claim,
    ];
    for request in requests {
        let path = request.uri().path().to_owned();
        let refused = stated(&server, request, device.clone()).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(
            refused.json()["detail"],
            "this route states no device",
            "{path}"
        );
    }
    assert_eq!(count(&server.cells[0], &creator, "message").await, 0);
    server.stop().await;
}

#[tokio::test]
async fn a_request_to_connect_crosses_with_no_device_statement() {
    let server = TestServer::start_pair_limited().await;
    let bob = TestClient::new_account(&server.cells[0]).await;
    let take = take_handle(&server.cells[0], &bob, "bob");
    assert_eq!(take.await.status, StatusCode::OK);
    server.advance(SETTLE_SECS);
    let alice = TestClient::new_account(&server.cells[1]).await;
    let body = json!({"handle": "bob", "sealed": b64url(&random_bytes(512))});
    let ask = alice.signed(&server.cells[1], Method::POST, "/v1/requests", Some(body));
    assert_eq!(ask.await.status, StatusCode::ACCEPTED);
    // Taken by the home, which refuses a device stated on this route.
    assert_eq!(count(&server.cells[0], &bob, "request").await, 1);
    spent(&server.cells[0], Class::CellConnectRequest, BY, 1);
    server.stop().await;
}

#[tokio::test]
async fn an_account_is_stated_only_on_a_handle_write() {
    let server = TestServer::start_pair().await;
    let owner = TestClient::new_account(&server.cells[0]).await;
    let key = b64url(owner.identity.verifying_key().as_bytes());
    let device = DeviceId::new(BY).unwrap().to_string();
    let host = TestHost::new();
    let (id, _code) = host.open(&server.cells[0]).await;
    let answer = || {
        let body = json!({"answer": b64url(&random_bytes(64))});
        Request::put(format!("/v1/pairings/{id}/answer"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap()
    };
    let with_account = format!("{device}; identity={key}");
    let refused = stated(&server, answer(), with_account.clone()).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let taken = stated(&server, answer(), device.clone()).await;
    assert_eq!(taken.status, StatusCode::NO_CONTENT);
    let pairing: PairingId = id.parse().unwrap();
    let row = server.cells[0]
        .state
        .store
        .pairing_get(pairing)
        .await
        .unwrap();
    assert_eq!(row.unwrap().answered_by.as_deref(), Some(device.as_str()));
    // A handle write without the account is refused.
    let take = Request::put("/v1/handles/eve").body(Body::empty()).unwrap();
    let refused = stated(&server, take, device).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    server.stop().await;
}
