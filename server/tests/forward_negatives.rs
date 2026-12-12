//! What a cell refuses of a peer's forward (docs/guidelines/cells.md C5, C7, C8; keys.md K1): a
//! `Flare-Forwarded-By` that is not the signer, a route that would be
//! forwarded again, a statement it cannot read, a network that is missing
//! or not one, and a signed request sent twice.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::json;
use support::TestResponse;
use support::agent::TestHost;
use support::client::{b64url, random_bytes};
use support::server::TestServer;

const FORWARDED_BY: &str = "flare-forwarded-by";
const AUTHENTICATED: &str = "flare-authenticated";
const NETWORK: &str = "flare-network";

/// `request` with `headers` added.
fn with(mut request: Request<Body>, headers: &[(&'static str, String)]) -> Request<Body> {
    for (name, value) in headers {
        request.headers_mut().insert(*name, value.parse().unwrap());
    }
    request
}

fn network() -> String {
    b64url(&random_bytes(32))
}

fn refused(response: &TestResponse, detail: &str) {
    assert_eq!(response.status, StatusCode::FORBIDDEN, "{detail}");
    assert_eq!(response.json()["detail"], detail);
}

/// A pairing opened on cell 0.
async fn pairing(server: &TestServer) -> String {
    TestHost::new().open(&server.cells[0]).await.0
}

/// A read of pairing `id` on cell 0, with `headers`.
fn read(id: &str, headers: &[(&'static str, String)]) -> Request<Body> {
    let request = Request::get(format!("/v1/pairings/{id}")).header(header::HOST, "c1.test");
    with(request.body(Body::empty()).unwrap(), headers)
}

#[tokio::test]
async fn a_forward_by_another_cell_than_the_signer_is_403() {
    let server = TestServer::start_pair().await;
    let id = pairing(&server).await;
    for by in ["c3.test", "c1.test"] {
        let request = read(&id, &[(FORWARDED_BY, by.to_owned()), (NETWORK, network())]);
        let answer = server.cells[0]
            .send(server.sign_as(1, 0, request).await)
            .await;
        refused(&answer, "forwarded by another cell than the signer");
    }
    server.stop().await;
}

#[tokio::test]
async fn a_handle_route_sent_to_a_cell_that_is_not_the_directory_is_a_loop() {
    let server = TestServer::start_pair().await;
    let paths = [
        "/v1/handles/ana",
        "/v1/key-log/head",
        "/v1/key-log/leaves",
        "/v1/key-log/accounts/ana",
    ];
    for path in paths {
        let request = Request::get(path).header(header::HOST, "c2.test");
        let headers = [(FORWARDED_BY, "c1.test".to_owned()), (NETWORK, network())];
        let request = with(request.body(Body::empty()).unwrap(), &headers);
        let answer = server.cells[1]
            .send(server.sign_as(0, 1, request).await)
            .await;
        refused(&answer, "forward loop");
    }
    server.stop().await;
}

#[tokio::test]
async fn a_forward_without_a_network_or_with_one_that_is_not_is_403() {
    let server = TestServer::start_pair().await;
    let id = pairing(&server).await;
    let by = (FORWARDED_BY, "c2.test".to_owned());
    for headers in [
        vec![by.clone()],
        vec![by.clone(), (NETWORK, "abc".to_owned())],
    ] {
        let answer = server.cells[0]
            .send(server.sign_as(1, 0, read(&id, &headers)).await)
            .await;
        refused(&answer, "the stated network is not one");
    }
    let fine = read(&id, &[by, (NETWORK, network())]);
    let answer = server.cells[0].send(server.sign_as(1, 0, fine).await).await;
    assert_eq!(answer.status, StatusCode::OK);
    server.stop().await;
}

#[tokio::test]
async fn a_statement_that_cannot_be_read_is_403() {
    let server = TestServer::start_pair().await;
    let id = pairing(&server).await;
    for stated in ["garbage", "abc@c2.test; identity=", "; identity=abc"] {
        let headers = [
            (FORWARDED_BY, "c2.test".to_owned()),
            (AUTHENTICATED, stated.to_owned()),
            (NETWORK, network()),
        ];
        let body = serde_json::to_vec(&json!({"answer": b64url(&random_bytes(64))})).unwrap();
        let answer = Request::put(format!("/v1/pairings/{id}/answer"))
            .header(header::HOST, "c1.test")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        let answer = with(answer, &headers);
        let answer = server.cells[0]
            .send(server.sign_as(1, 0, answer).await)
            .await;
        refused(&answer, "the statement is not about a device of the signer");
    }
    server.stop().await;
}

#[tokio::test]
async fn a_cell_signed_request_sent_twice_is_refused_the_second_time() {
    let server = TestServer::start_pair().await;
    let id = pairing(&server).await;
    let request = read(
        &id,
        &[(FORWARDED_BY, "c2.test".to_owned()), (NETWORK, network())],
    );
    let (parts, body) = server.sign_as(1, 0, request).await.into_parts();
    let again = || {
        let mut request = Request::get(parts.uri.clone()).body(Body::empty()).unwrap();
        *request.headers_mut() = parts.headers.clone();
        request
    };
    drop(body);
    assert_eq!(server.cells[0].send(again()).await.status, StatusCode::OK);
    let replayed = server.cells[0].send(again()).await;
    assert_eq!(replayed.status, StatusCode::FORBIDDEN);
    server.stop().await;
}
