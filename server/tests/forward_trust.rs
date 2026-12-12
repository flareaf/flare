//! What a cell takes from a peer, and from a client that pretends to be one (docs/guidelines/cells.md C5, C7, C8; decision 33).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::address::{DeviceId, PairingId};
use flare_server::cells::forward::statement::network_for;
use flare_server::cells::peers::PeerClient;
use flare_server::keylog::log::SETTLE_SECS;
use serde_json::{Value, json};
use support::agent::TestHost;
use support::client::{Signing, TestClient, b64url, random_bytes};
use support::group::{TestGroup, mailbox};
use support::logs::capture;
use support::server::TestServer;
use support::{TestCell, TestResponse};

const FORWARDED_BY: &str = "flare-forwarded-by";
const AUTHENTICATED: &str = "flare-authenticated";
const NETWORK: &str = "flare-network";
const REQUEST_ID: &str = "flare-request-id";

/// `request` with `headers` added.
fn with(mut request: Request<Body>, headers: &[(&'static str, String)]) -> Request<Body> {
    for (name, value) in headers {
        let value = value.parse().unwrap();
        request.headers_mut().insert(*name, value);
    }
    request
}

/// A statement about `device` of the account with `identity`.
fn about(device: &str, identity: &TestClient) -> String {
    let key = b64url(identity.identity.verifying_key().as_bytes());
    format!("{device}; identity={key}")
}

fn network() -> String {
    b64url(&random_bytes(32))
}

fn message(group: &TestGroup) -> Request<Body> {
    let request = Request::post(format!("/v1/groups/{}/messages", group.group_id))
        .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
        .header(header::CONTENT_TYPE, "message/mls")
        .header("idempotency-key", b64url(&random_bytes(12)));
    request.body(Body::from(b"hello".to_vec())).unwrap()
}

async fn messages(cell: &TestCell, client: &TestClient) -> usize {
    let lines = mailbox(cell, client).await;
    lines
        .iter()
        .filter(|line| line["kind"] == "message")
        .count()
}

#[tokio::test]
async fn forged_statement_headers_from_a_client_are_removed() {
    let server = TestServer::start_pair().await;
    let alice = TestClient::new_account(&server.cells[1]).await;
    let bob = TestClient::new_account(&server.cells[1]).await;
    let forged = [
        (AUTHENTICATED, about(bob.id(), &bob)),
        (NETWORK, network()),
        (REQUEST_ID, "a".repeat(26)),
    ];
    let cell = &server.cells[1];
    let nonce = alice.nonce(cell).await;
    let signing = Signing {
        keyid: alice.id(),
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let listed = alice.request(cell, Method::GET, "/v1/agents", None, &signing);
    let listed = cell.send(with(listed, &forged)).await;
    assert_eq!(listed.status, StatusCode::OK);
    let unsigned = Request::get("/v1/agents").header(header::HOST, "c2.test");
    let unsigned = with(unsigned.body(Body::empty()).unwrap(), &forged);
    assert_eq!(cell.send(unsigned).await.status, StatusCode::UNAUTHORIZED);
    // A forward from here states the real signer.
    let host = TestHost::new();
    let (id, _code) = host.open(&server.cells[0]).await;
    let nonce = alice.nonce(cell).await;
    let signing = Signing {
        keyid: alice.id(),
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let body = serde_json::to_vec(&json!({"answer": b64url(&random_bytes(64))})).unwrap();
    let path = format!("/v1/pairings/{id}/answer");
    let answer = alice.request(cell, Method::PUT, &path, Some(&body), &signing);
    assert_eq!(
        cell.send(with(answer, &forged)).await.status,
        StatusCode::NO_CONTENT
    );
    let id: PairingId = id.parse().unwrap();
    let row = server.cells[0].state.store.pairing_get(id).await.unwrap();
    assert_eq!(row.unwrap().answered_by.as_deref(), Some(alice.id()));
    server.stop().await;
}

#[tokio::test]
async fn forwarded_by_without_cell_signature_is_403() {
    let server = TestServer::start_pair().await;
    let host = TestHost::new();
    let (id, _code) = host.open(&server.cells[0]).await;
    let read = || {
        let request = Request::get(format!("/v1/pairings/{id}")).header(header::HOST, "c1.test");
        let request = request.body(Body::empty()).unwrap();
        with(
            request,
            &[(FORWARDED_BY, "c2.test".to_owned()), (NETWORK, network())],
        )
    };
    assert_eq!(
        server.cells[0].send(read()).await.status,
        StatusCode::FORBIDDEN
    );
    // Signed by the peer, but for its own host.
    let signed = server.sign_as(1, 1, read()).await;
    assert_eq!(
        server.cells[0].send(signed).await.status,
        StatusCode::FORBIDDEN
    );
    let fine = server.sign_as(1, 0, read()).await;
    assert_eq!(server.cells[0].send(fine).await.status, StatusCode::OK);
    server.stop().await;
}

#[tokio::test]
async fn forward_loop_is_refused() {
    let server = TestServer::start_pair().await;
    let creator = TestClient::new_account(&server.cells[0]).await;
    let group = TestGroup::create(&server.cells[0], &creator).await;
    let headers = [(FORWARDED_BY, "c1.test".to_owned()), (NETWORK, network())];
    let looped = server.sign_as(0, 1, with(message(&group), &headers)).await;
    let refused = server.cells[1].send(looped).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(refused.json()["detail"], "forward loop");
    assert_eq!(messages(&server.cells[0], &creator).await, 0);
    server.stop().await;
}

#[tokio::test]
async fn a_statement_is_accepted_only_where_a_cell_forwards() {
    let server = TestServer::start_pair().await;
    let owner = TestClient::new_account(&server.cells[0]).await;
    let laptop = owner.add_device(&server.cells[0]).await;
    let elsewhere = DeviceId::new("c2.test").unwrap().to_string();
    let statement = [
        (FORWARDED_BY, "c2.test".to_owned()),
        (AUTHENTICATED, about(&elsewhere, &owner)),
        (NETWORK, network()),
    ];
    let delete = Request::delete(format!("/v1/devices/{}", laptop.id()));
    let delete = with(delete.body(Body::empty()).unwrap(), &statement);
    let refused = server.cells[0]
        .send(server.sign_as(1, 0, delete).await)
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let id: DeviceId = laptop.id().parse().unwrap();
    let row = server.cells[0].state.store.device_get(id).await.unwrap();
    assert!(row.unwrap().removed_at.is_none());
    // On a route a cell forwards, about a device of another cell than the
    // signer.
    let group = TestGroup::create(&server.cells[0], &owner).await;
    let statement = [
        (FORWARDED_BY, "c2.test".to_owned()),
        (AUTHENTICATED, about(owner.id(), &owner)),
        (NETWORK, network()),
    ];
    let send = with(message(&group), &statement);
    let refused = server.cells[0].send(server.sign_as(1, 0, send).await).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(messages(&server.cells[0], &owner).await, 0);
    server.stop().await;
}

#[tokio::test]
async fn a_handle_write_is_taken_only_from_the_accounts_home() {
    let server = TestServer::start_pair().await;
    let owner = TestClient::new_account(&server.cells[0]).await;
    let device = DeviceId::new("c2.test").unwrap().to_string();
    let statement = [
        (FORWARDED_BY, "c2.test".to_owned()),
        (AUTHENTICATED, about(&device, &owner)),
        (NETWORK, network()),
    ];
    let take = Request::put("/v1/handles/eve").body(Body::empty()).unwrap();
    let take = server.sign_as(1, 0, with(take, &statement)).await;
    let refused = server.cells[0].send(take).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(refused.json()["detail"], "not the account's home");
    server.advance(SETTLE_SECS);
    let lookup = Request::get("/v1/handles/eve").header(header::HOST, "c1.test");
    let found = server.cells[0]
        .send(lookup.body(Body::empty()).unwrap())
        .await;
    assert_eq!(found.status, StatusCode::NOT_FOUND);
    server.stop().await;
}

/// The lines whose `request_id` is `id`.
fn lines_of(text: &str, id: &str) -> Vec<Value> {
    let lines = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap());
    lines.filter(|line| line["request_id"] == id).collect()
}

fn request_id(response: &TestResponse) -> String {
    response.headers["x-request-id"]
        .to_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn a_forwarded_request_is_logged_with_the_forwarding_cells_id() {
    let (lines, _guard) = capture();
    let server = TestServer::start_pair().await;
    let creator = TestClient::new_account(&server.cells[0]).await;
    let group = TestGroup::create(&server.cells[0], &creator).await;
    // Another test's thread may have cached a callsite as of no interest
    // while this one's subscriber was being set.
    tracing::callsite::rebuild_interest_cache();
    let sent = server.cells[1].send(message(&group)).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    let theirs = request_id(&sent);
    let text = lines.text();
    let at_home = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap());
    let logged: Vec<Value> = at_home
        .filter(|line| line["message"] == "request" && line["forwarded_id"] == theirs.as_str())
        .collect();
    assert_eq!(logged.len(), 1, "{text}");
    assert_ne!(logged[0]["request_id"], theirs.as_str());
    let statement = [
        (FORWARDED_BY, "c2.test".to_owned()),
        (NETWORK, network()),
        (REQUEST_ID, "NOT-AN-ID".to_owned()),
    ];
    let odd = server
        .sign_as(1, 0, with(message(&group), &statement))
        .await;
    let answered = server.cells[0].send(odd).await;
    assert_eq!(answered.status, StatusCode::ACCEPTED);
    let mine = lines_of(&lines.text(), &request_id(&answered));
    assert!(!mine.is_empty());
    assert!(mine.iter().all(|line| line.get("forwarded_id").is_none()));
    server.stop().await;
}

#[tokio::test]
async fn a_peers_network_key_differs_by_peer_and_names_no_address() {
    let cell = TestCell::start().await;
    let key = cell.state.limiter.network_key(&Default::default(), None);
    let client = &cell.state.peer_client;
    let (one, two) = (
        network_for(client, "c2.test", &key),
        network_for(client, "c3.test", &key),
    );
    assert_eq!((one.len(), two.len()), (43, 43));
    assert_ne!(one, two);
    assert_ne!(one, key);
    let again = PeerClient::new(
        cell.state.http.clone(),
        Arc::clone(&cell.state.cell_key),
        Arc::clone(&cell.state.peers),
        cell.state.clock.clone(),
        cell.host.clone(),
    );
    assert_ne!(network_for(&again, "c2.test", &key), one);
}
