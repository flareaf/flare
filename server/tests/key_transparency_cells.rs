//! Key transparency across cells (docs/guidelines/keys.md K5, K6;
//! cells.md C6, C7; decision 42): the directory alone holds the VRF key
//! and the leaves, another cell forwards lookups, pages and account proofs
//! to it, and a client checks them against the directory's keys alike;
//! a claim asks the directory nothing.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use flare_server::auth::tokens::b64;
use flare_server::keylog::log::SETTLE_SECS;
use flare_server::keylog::tree;
use support::client::{TestClient, b64url, random_bytes};
use support::keylog::{
    bytes, directory_key, get, key, pin_vrf_key, remove_handle, take_handle, verify_account,
    verify_lookup,
};
use support::server::TestServer;

#[tokio::test]
async fn a_lookup_through_another_cell_verifies() {
    let server = TestServer::start_pair().await;
    let (directory, other) = (&server.cells[0], &server.cells[1]);
    let carol = TestClient::new_account(other).await;
    assert_eq!(
        take_handle(other, &carol, "carol").await.status,
        StatusCode::OK
    );
    server.advance(SETTLE_SECS);
    let cell_key = directory_key(other).await;
    assert_eq!(cell_key, directory.state.cell_key.verifying_key());
    let vrf_key = pin_vrf_key(other, &cell_key).await;
    let record = get(other, "/v1/handles/carol").await.json();
    assert_eq!(record["home"], "c2.test");
    assert!(verify_lookup(&record, "carol", &cell_key, &vrf_key));
    server.stop().await;
}

#[tokio::test]
async fn leaves_through_another_cell_are_the_directorys() {
    let server = TestServer::start_pair().await;
    TestClient::new_account(&server.cells[0]).await;
    TestClient::new_account(&server.cells[1]).await;
    server.advance(SETTLE_SECS);
    let path = "/v1/key-log/leaves?start=1&count=2";
    let (direct, through) = (
        get(&server.cells[0], path).await,
        get(&server.cells[1], path).await,
    );
    assert_eq!(
        (direct.status, through.status),
        (StatusCode::OK, StatusCode::OK)
    );
    assert_eq!(direct.body, through.body);
    assert_eq!(through.json()["leaves"].as_array().unwrap().len(), 2);
    let other = &server.cells[1].state;
    assert_eq!(other.store.log_view(i64::MAX, None).await.unwrap().size, 0);
    assert!(other.vrf.is_none());
    assert!(!other.config.vrf_key.exists());
    assert!(server.cells[0].state.config.vrf_key.exists());
    server.stop().await;
}

#[tokio::test]
async fn an_accounts_proof_through_another_cell_verifies() {
    let server = TestServer::start_pair().await;
    let other = &server.cells[1];
    server.advance(SETTLE_SECS);
    let held = get(other, "/v1/key-log/head").await.json();
    let ben = TestClient::new_account(other).await;
    server.advance(SETTLE_SECS);
    let cell_key = directory_key(other).await;
    let vrf_key = pin_vrf_key(other, &cell_key).await;
    let size = held["size"].as_u64().unwrap();
    let path = format!("/v1/key-log/accounts/{}?from={size}", b64(&key(&ben)));
    let proof = get(other, &path).await;
    assert_eq!(proof.status, StatusCode::OK);
    let proof = proof.json();
    assert!(verify_account(&proof, key(&ben), &cell_key, &vrf_key));
    let head = &proof["head"];
    let consistency: Vec<_> = head["consistency"]
        .as_array()
        .unwrap()
        .iter()
        .map(bytes)
        .collect();
    let (old, new) = (bytes(&held["root"]), bytes(&head["root"]));
    assert!(tree::verify_consistency(
        size,
        head["size"].as_u64().unwrap(),
        &old,
        &new,
        &consistency
    ));
    server.stop().await;
}

#[tokio::test]
async fn a_claim_while_the_directory_is_down_still_works() {
    let mut server = TestServer::start_pair().await;
    let ben = TestClient::new_account(&server.cells[1]).await;
    let packages = ben.publish_key_packages(&server.cells[1], 1).await;
    let token = ben.invite(&server.cells[1]).await;
    server.advance(SETTLE_SECS);
    server.stop_cell(0).await;
    let claimed = server.cells[1].claim(&token).await;
    assert_eq!(claimed.key_packages(), Ok(packages));
    assert_eq!(claimed.json()["identity_key"], b64(&key(&ben)));
    let path = format!("/v1/key-log/accounts/{}", b64(&key(&ben)));
    let proof = get(&server.cells[1], &path).await;
    assert_eq!(proof.status, StatusCode::SERVICE_UNAVAILABLE);
    server.stop().await;
}

#[tokio::test]
async fn account_proofs_follow_the_directory_route() {
    let server = TestServer::start_pair().await;
    let ana = TestClient::new_account(&server.cells[0]).await;
    server.advance(SETTLE_SECS);
    let path = format!("/v1/key-log/accounts/{}", b64(&key(&ana)));
    let (direct, through) = (
        get(&server.cells[0], &path).await,
        get(&server.cells[1], &path).await,
    );
    assert_eq!(through.status, StatusCode::OK);
    assert_eq!(direct.body, through.body);
    // A peer's statement on the route, sent to a cell that is not the
    // directory, would be forwarded again.
    let request = Request::get(&path).header(header::HOST, "c2.test");
    let mut request = request.body(Body::empty()).unwrap();
    let headers = request.headers_mut();
    headers.insert("flare-forwarded-by", "c1.test".parse().unwrap());
    headers.insert("flare-network", b64url(&random_bytes(32)).parse().unwrap());
    let answer = server.cells[1]
        .send(server.sign_as(0, 1, request).await)
        .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert_eq!(answer.json()["detail"], "forward loop");
    server.stop().await;
}

#[tokio::test]
async fn a_handle_is_freed_through_the_cell_that_is_not_the_directory() {
    let server = TestServer::start_pair().await;
    let (directory, other) = (&server.cells[0], &server.cells[1]);
    let carol = TestClient::new_account(other).await;
    assert_eq!(
        take_handle(other, &carol, "carol").await.status,
        StatusCode::OK
    );
    server.advance(SETTLE_SECS);
    // The opening rides in the forwarded request's query, under its
    // signature.
    let freed = remove_handle(other, &carol, "carol").await;
    assert_eq!(freed.status, StatusCode::NO_CONTENT, "{:?}", freed.body);
    server.advance(SETTLE_SECS);
    for cell in [directory, other] {
        let found = get(cell, "/v1/handles/carol").await;
        assert_eq!(found.status, StatusCode::NOT_FOUND);
    }
    server.stop().await;
}
