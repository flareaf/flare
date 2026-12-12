//! Refusals the handlers do not write (docs/guidelines/keys.md K1;
//! ARCHITECTURE.md §5): what axum answers by itself leaves as a problem
//! body like every other refusal, a request that stalls is answered in
//! time, and a body no signature covers is never read under a signature.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{Method, Request, StatusCode, header};
use flare_server::refusal;
use serde_json::json;
use support::client::{Signing, TestClient};
use support::stream::{device_with, next_line, next_seqs, queue, stream};
use support::{TestCell, TestResponse};

const ACCOUNTS: &str = "/v1/accounts";
const ACKS: &str = "/v1/mailbox/acks";
const PROBLEM: &str = "application/problem+json";

/// The problem a response is: its status and title, having checked that
/// the body says the same status and has a detail.
fn problem(response: &TestResponse) -> (u16, String) {
    assert_eq!(response.headers[header::CONTENT_TYPE], PROBLEM);
    let body = response.json();
    assert_eq!(body["type"], "about:blank");
    assert_eq!(body["status"], response.status.as_u16());
    assert!(body["detail"].as_str().is_some_and(|text| !text.is_empty()));
    let code = body["code"].as_str().unwrap();
    assert!(refusal::codes().any(|known| known == code), "{code}");
    let title = body["title"].as_str().unwrap().to_owned();
    (response.status.as_u16(), title)
}

/// A registration with this body, signed by a key that is nobody's yet,
/// with the `Content-Type` of JSON or with none.
async fn post(cell: &TestCell, json: bool, body: &[u8]) -> Request<Body> {
    let client = TestClient::generate();
    let (keyid, nonce) = (client.key_id(), client.nonce(cell).await);
    let with = Signing {
        keyid: &keyid,
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let request = client.request(cell, Method::POST, ACCOUNTS, Some(body), &with);
    let (mut parts, body) = request.into_parts();
    if !json {
        parts.headers.remove(header::CONTENT_TYPE);
    }
    Request::from_parts(parts, body)
}

/// The numbers the mailbox holds.
async fn held(cell: &TestCell, mailbox_id: i64) -> (Option<u64>, u64) {
    let held = cell.state.store.held(mailbox_id).await.unwrap();
    (held.oldest, held.next)
}

#[tokio::test]
async fn a_body_that_cannot_be_read_is_a_problem() {
    let cell = TestCell::start().await;
    // Signed, or the request is refused 401 before its body is looked at.
    let cases = [
        (true, "not json", (400, "Bad Request")),
        (
            true,
            r#"{"identity_key": 1}"#,
            (422, "Unprocessable Content"),
        ),
        (false, "{}", (415, "Unsupported Media Type")),
    ];
    for (json, body, (status, title)) in cases {
        let request = post(&cell, json, body.as_bytes()).await;
        let response = cell.send(request).await;
        assert_eq!(problem(&response), (status, title.to_owned()));
    }
}

#[tokio::test]
async fn a_body_over_the_limit_is_a_problem() {
    let cell = TestCell::start().await;
    // Signed, so the digest layer reads the body, and the limit is that
    // layer's. Unsigned, it would be refused 401 with its body unread.
    let over = vec![b' '; flare_server::MAX_BODY + 1];
    let response = cell.send(post(&cell, true, &over).await).await;
    assert_eq!(problem(&response), (413, "Content Too Large".to_owned()));
}

#[tokio::test]
async fn an_unknown_path_and_a_wrong_method_are_problems() {
    let cell = TestCell::start().await;
    let unknown = Request::get("/v1/nowhere").body(Body::empty()).unwrap();
    let response = cell.send(unknown).await;
    assert_eq!(response.headers[header::CONTENT_TYPE], PROBLEM);
    assert_eq!(
        response.json(),
        json!({"type": "about:blank", "title": "Not Found", "status": 404, "code": "not_found"})
    );

    let wrong = Request::put(ACCOUNTS).body(Body::empty()).unwrap();
    let response = cell.send(wrong).await;
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.json()["title"], "Method Not Allowed");
    // What the refusal said in its headers is kept.
    assert_eq!(response.headers[header::ALLOW], "POST");
}

#[tokio::test]
async fn a_query_that_cannot_be_read_is_a_problem() {
    let cell = TestCell::start().await;
    let client = TestClient::new_account(&cell).await;
    let path = "/v1/mailbox?follow=perhaps";
    let response = client.signed(&cell, Method::GET, path, None).await;
    assert_eq!(problem(&response), (400, "Bad Request".to_owned()));
}

#[tokio::test(start_paused = true)]
async fn a_request_that_stalls_is_answered_in_time() {
    let cell = TestCell::start().await;
    // A body that claims a digest is read before any handler runs, and this
    // one never arrives. Time is the test's: thirty seconds pass at once.
    let never = tokio_stream::pending::<Result<Bytes, std::io::Error>>();
    let request = Request::post(ACCOUNTS)
        .header("content-digest", "sha-256=:AAAA:")
        .body(Body::from_stream(never));
    let started = tokio::time::Instant::now();
    let response = cell.send(request.unwrap()).await;
    assert_eq!(problem(&response), (408, "Request Timeout".to_owned()));
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(30) && took < Duration::from_secs(31));
}

#[tokio::test(start_paused = true)]
async fn a_followed_stream_outlives_the_deadline() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 0).await;
    let mut body = stream(&cell, &client, "").await;
    // The deadline is for answering, and a stream is answered at once.
    // Time is the test's: a minute passes, and the stream pinged twice in
    // it and still delivers.
    tokio::time::sleep(Duration::from_secs(60)).await;
    for _ in 0..2 {
        assert_eq!(next_line(&mut body).await, json!({"type": "ping"}));
    }
    queue(&cell, mailbox_id, b"late").await;
    assert_eq!(next_seqs(&mut body, 1).await, [1]);
}

#[tokio::test]
async fn a_signature_without_a_digest_covers_no_body() {
    let cell = TestCell::start().await;
    let (client, mailbox_id) = device_with(&cell, 2).await;
    // Signed as a request with no body, then sent with one. Over HTTP/2 no
    // header has to announce a body, so nothing in the signed part gives
    // it away.
    let nonce = client.nonce(&cell).await;
    let with = Signing {
        keyid: client.id(),
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let signed = client.request(&cell, Method::POST, ACKS, None, &with);
    let (mut parts, _) = signed.into_parts();
    let json = header::HeaderValue::from_static("application/json");
    parts.headers.insert(header::CONTENT_TYPE, json);
    let smuggled = Request::from_parts(parts, Body::from(r#"{"through_seq": 2}"#));

    let response = cell.send(smuggled).await;
    // The handler was given an empty body, which is no acknowledgement.
    assert_eq!(problem(&response), (400, "Bad Request".to_owned()));
    assert_eq!(held(&cell, mailbox_id).await, (Some(1), 3));
}
