//! Forwarding of groups, keys, handles, requests, windows and registration (docs/guidelines/cells.md C2, C7; ARCHITECTURE.md §9).
//!
//! Two cells on loopback: a client talks to its own cell, which forwards
//! what is homed on the other.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::keylog::log::SETTLE_SECS;
use serde_json::json;
use support::client::{Signing, TestClient, b64url, random_bytes};
use support::engagement::{decline, fetch, open_seat, put_bundle};
use support::group::{TestGroup, claimed_refs, kinds, mailbox, welcome};
use support::keylog::{opening_for, take_handle};
use support::server::TestServer;
use support::{START, TestCell, TestResponse};

fn message(group: &TestGroup, bearer: &str, bytes: &[u8]) -> Request<Body> {
    let path = format!("/v1/groups/{}/messages", group.group_id);
    let request = Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .header(header::CONTENT_TYPE, "message/mls")
        .header("idempotency-key", b64url(&random_bytes(16)));
    request.body(Body::from(bytes.to_vec())).unwrap()
}

async fn take(cell: &TestCell, client: &TestClient, handle: &str) -> StatusCode {
    take_handle(cell, client, handle).await.status
}

async fn lookup(cell: &TestCell, handle: &str) -> TestResponse {
    let request = Request::get(format!("/v1/handles/{handle}")).header(header::HOST, &cell.host);
    cell.send(request.body(Body::empty()).unwrap()).await
}

async fn ask(cell: &TestCell, client: &TestClient, handle: &str) -> StatusCode {
    let body = json!({"handle": handle, "sealed": b64url(&random_bytes(512))});
    let asked = client.signed(cell, Method::POST, "/v1/requests", Some(body));
    asked.await.status
}

#[tokio::test]
async fn commit_for_group_on_other_cell_is_forwarded() {
    let server = TestServer::start_pair().await;
    let creator = TestClient::new_account(&server.cells[0]).await;
    let mut group = TestGroup::create(&server.cells[0], &creator).await;
    let committed = group.commit(&server.cells[1], Vec::new(), &[]).await;
    assert_eq!(committed.status, StatusCode::OK, "{:?}", committed.body);
    assert_eq!(group.epoch, 1);
    // The home is at epoch 1: a commit there from epoch 1 is taken.
    let next = group.commit(&server.cells[0], Vec::new(), &[]).await;
    assert_eq!(next.status, StatusCode::OK);
    server.stop().await;
}

#[tokio::test]
async fn send_for_group_on_other_cell_is_forwarded() {
    let server = TestServer::start_pair().await;
    let creator = TestClient::new_account(&server.cells[0]).await;
    let group = TestGroup::create(&server.cells[0], &creator).await;
    let bytes = random_bytes(100);
    let sent = server.cells[1]
        .send(message(&group, &group.bearer(), &bytes))
        .await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    let lines = mailbox(&server.cells[0], &creator).await;
    assert_eq!(lines.last().unwrap()["ciphertext"], b64url(&bytes));
    let wrong = b64url(&random_bytes(32));
    let refused = server.cells[1].send(message(&group, &wrong, b"x")).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    assert_eq!(refused.json()["detail"], "delivery token");
    server.stop().await;
}

#[tokio::test]
async fn a_forwarded_commit_carries_its_welcome_unchanged() {
    let server = TestServer::start_pair().await;
    let home = &server.cells[0];
    let creator = TestClient::new_account(home).await;
    let other = TestClient::new_account(home).await;
    let laptop = other.add_device(home).await;
    let mut group = TestGroup::create(home, &creator).await;
    laptop.publish_key_packages(home, 1).await;
    let refs = claimed_refs(home, &other).await;
    assert_eq!(refs.len(), 2);
    let bytes = random_bytes(80);
    let committed = group
        .commit(&server.cells[1], vec![welcome(&refs, &bytes)], &[])
        .await;
    assert_eq!(committed.status, StatusCode::OK);
    for device in [&other, &laptop] {
        let lines = mailbox(home, device).await;
        assert_eq!(kinds(&lines), ["welcome"]);
        assert_eq!(lines[0]["ciphertext"], b64url(&bytes));
    }
    server.stop().await;
}

#[tokio::test]
async fn claim_with_token_minted_on_other_cell() {
    let server = TestServer::start_pair().await;
    let owner = TestClient::new_account(&server.cells[0]).await;
    let published = owner.publish_key_packages(&server.cells[0], 1).await;
    let token = owner.invite_once(&server.cells[0]).await;
    let claimed = server.cells[1].claim(&token).await;
    assert_eq!(claimed.key_packages(), Ok(published));
    // The `once` token was spent on its home.
    let again = server.cells[1].claim(&token).await;
    assert_eq!(again.status, StatusCode::UNAUTHORIZED);
    server.stop().await;
}

#[tokio::test]
async fn handle_take_on_second_cell_reaches_directory() {
    let server = TestServer::start_pair().await;
    let device = TestClient::new_account(&server.cells[1]).await;
    assert_eq!(
        take(&server.cells[1], &device, "carol").await,
        StatusCode::OK
    );
    server.advance(SETTLE_SECS);
    let identity = b64url(device.identity.verifying_key().as_bytes());
    for cell in &server.cells {
        let found = lookup(cell, "carol").await;
        assert_eq!(found.status, StatusCode::OK, "{}", cell.host);
        let record = found.json();
        assert_eq!(record["home"], "c2.test");
        assert_eq!(record["identity_key"], identity.as_str());
    }
    server.stop().await;
}

#[tokio::test]
async fn request_to_connect_crosses_cells() {
    let server = TestServer::start_pair().await;
    let alice = TestClient::new_account(&server.cells[0]).await;
    let bob = TestClient::new_account(&server.cells[1]).await;
    assert_eq!(
        take(&server.cells[0], &alice, "alice").await,
        StatusCode::OK
    );
    assert_eq!(take(&server.cells[1], &bob, "bob").await, StatusCode::OK);
    server.advance(SETTLE_SECS);
    assert_eq!(
        ask(&server.cells[0], &alice, "bob").await,
        StatusCode::ACCEPTED
    );
    assert_eq!(kinds(&mailbox(&server.cells[1], &bob).await), ["request"]);
    assert_eq!(
        ask(&server.cells[1], &bob, "alice").await,
        StatusCode::ACCEPTED
    );
    assert_eq!(kinds(&mailbox(&server.cells[0], &alice).await), ["request"]);
    server.stop().await;
}

#[tokio::test]
async fn a_link_offer_reaches_the_cell_of_its_window() {
    let server = TestServer::start_pair().await;
    let open = Request::post("/v1/link-windows").header(header::HOST, "c2.test");
    let opened = server.cells[1]
        .send(open.body(Body::empty()).unwrap())
        .await;
    assert_eq!(opened.status, StatusCode::CREATED);
    let window_id = opened.json()["window_id"].as_str().unwrap().to_owned();
    let device = TestClient::new_account(&server.cells[0]).await;
    let sealed = b64url(&random_bytes(64));
    let path = format!("/v1/link-windows/{window_id}/offer");
    let offered = device
        .signed(
            &server.cells[0],
            Method::PUT,
            &path,
            Some(json!({"sealed": sealed})),
        )
        .await;
    assert_eq!(offered.status, StatusCode::NO_CONTENT);
    for cell in [&server.cells[1], &server.cells[0]] {
        let get = Request::get(format!("/v1/link-windows/{window_id}"));
        let window = cell
            .send(
                get.header(header::HOST, &cell.host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(window.status, StatusCode::OK, "{}", cell.host);
        assert_eq!(window.json()["state"], "offered");
        assert_eq!(window.json()["sealed"], sealed.as_str());
    }
    server.stop().await;
}

#[tokio::test]
async fn registration_is_never_forwarded() {
    let server = TestServer::start_pair().await;
    let owner = TestClient::new_account(&server.cells[0]).await;
    let new = TestClient {
        identity: owner.identity.clone(),
        ..TestClient::generate()
    };
    let added = new
        .register(&server.cells[1], "/v1/devices", &new.device_body())
        .await;
    assert_eq!(added.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(added.json()["detail"], "credential");
    let registered = server.cells[0].state.store.key_registered(new.device_key());
    assert!(!registered.await.unwrap());
    // Signed for the account's own cell, sent to the other: refused there.
    let nonce = new.nonce(&server.cells[1]).await;
    let with = Signing {
        keyid: &new.key_id(),
        nonce: &nonce,
        created: server.cells[1].clock.unix(),
    };
    let body = serde_json::to_vec(&new.device_body()).unwrap();
    let request = new.request(
        &server.cells[0],
        Method::POST,
        "/v1/devices",
        Some(&body),
        &with,
    );
    assert_eq!(
        server.cells[1].send(request).await.status,
        StatusCode::UNAUTHORIZED
    );
    let registered = server.cells[0].state.store.key_registered(new.device_key());
    assert!(!registered.await.unwrap());
    let there = TestClient::new_account(&server.cells[1]).await;
    let identity = there.identity.verifying_key().to_bytes();
    let home = server.cells[0]
        .state
        .store
        .home_get(identity)
        .await
        .unwrap();
    assert_eq!(home.as_deref(), Some("c2.test"));
    server.stop().await;
}

#[tokio::test]
async fn a_signature_for_another_cell_is_not_forwarded() {
    let server = TestServer::start_pair().await;
    let device = TestClient::new_account(&server.cells[1]).await;
    let nonce = device.nonce(&server.cells[1]).await;
    let with = Signing {
        keyid: device.id(),
        nonce: &nonce,
        created: server.cells[1].clock.unix(),
    };
    let path = "/v1/handles/dave";
    let body = json!({"opening": b64url(&opening_for(&device, "dave"))});
    let body = serde_json::to_vec(&body).unwrap();
    let request = device.request(&server.cells[0], Method::PUT, path, Some(&body), &with);
    let refused = server.cells[1].send(request).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    server.advance(SETTLE_SECS);
    assert_eq!(
        lookup(&server.cells[0], "dave").await.status,
        StatusCode::NOT_FOUND
    );
    server.stop().await;
}

#[tokio::test]
async fn an_engagement_token_is_spent_on_its_home() {
    let server = TestServer::start_pair().await;
    let home = &server.cells[0];
    let sponsor = TestClient::new_account(home).await;
    let group = TestGroup::create(home, &sponsor).await;
    let seat = open_seat(home, &sponsor, &group, START + 3600).await;
    put_bundle(home, &sponsor, &seat, 0, b"sealed").await;
    let fetched = fetch(&server.cells[1], &seat).await;
    assert_eq!(fetched.status, StatusCode::OK, "{:?}", fetched.body);
    assert_eq!(fetched.json()["bundle"], b64url(b"sealed"));
    let declined = decline(&server.cells[1], &seat).await;
    assert_eq!(declined.status, StatusCode::NO_CONTENT);
    assert_eq!(kinds(&mailbox(home, &sponsor).await), ["seat"]);
    let again = fetch(&server.cells[1], &seat).await;
    assert_eq!(again.status, StatusCode::GONE);
    assert_eq!(again.json()["code"], "engagement_gone");
    server.stop().await;
}
