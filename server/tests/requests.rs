//! Requests to connect (docs/guidelines/delivery.md D5, D10): one size and
//! no content, queued in every mailbox of the account's person devices and
//! woken there, the newest hundred kept, limited by account and network
//! before anything else, and answered alike whether the handle exists or
//! not.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::{Method, StatusCode};
use flare_server::keylog::log;
use serde_json::{Value, json};
use support::client::{TestClient, b64url, post_json, random_bytes};
use support::group::mailbox;
use support::keylog::take_handle;
use support::stream::{next_line, no_line_within, open_turns, stream};
use support::{TestCell, TestResponse};

const REQUESTS: &str = "/v1/requests";

/// `by` asks `handle` with these sealed bytes.
async fn ask_with(cell: &TestCell, by: &TestClient, handle: &str, sealed: &str) -> TestResponse {
    let body = json!({"handle": handle, "sealed": sealed});
    by.signed(cell, Method::POST, REQUESTS, Some(body)).await
}

/// `by` asks `handle` with 512 random bytes, and returns them with the
/// answer's status.
async fn ask(cell: &TestCell, by: &TestClient, handle: &str) -> (StatusCode, Vec<u8>) {
    let sealed = random_bytes(512);
    let answered = ask_with(cell, by, handle, &b64url(&sealed)).await;
    (answered.status, sealed)
}

/// A new account that holds `handle`.
async fn holder(cell: &TestCell, handle: &str) -> TestClient {
    let client = TestClient::new_account(cell).await;
    let taken = take_handle(cell, &client, handle).await;
    assert_eq!(taken.status, StatusCode::OK);
    // A request's handle is resolved from the settled head (K6).
    cell.advance(log::SETTLE_SECS);
    client
}

fn requests(lines: &[Value]) -> Vec<&Value> {
    lines
        .iter()
        .filter(|line| line["kind"] == "request")
        .collect()
}

#[tokio::test]
async fn request_reaches_every_device_of_the_account() {
    let cell = TestCell::start().await;
    let sam = holder(&cell, "sam").await;
    let laptop = sam.add_device(&cell).await;
    let asker = TestClient::new_account(&cell).await;
    let (status, sealed) = ask(&cell, &asker, "sam").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    for device in [&sam, &laptop] {
        let lines = mailbox(&cell, device).await;
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["kind"], "request");
        assert_eq!(lines[0]["group_id"], Value::Null);
        assert_eq!(lines[0]["ciphertext"], b64url(&sealed));
    }
    assert!(mailbox(&cell, &asker).await.is_empty());
}

#[tokio::test]
async fn request_skips_agents_and_removed_devices() {
    let cell = TestCell::start().await;
    let sam = holder(&cell, "sam").await;
    let agent = sam.store_agent(&cell, None).await;
    let lost = sam.add_device(&cell).await;
    let path = format!("/v1/devices/{}", lost.id());
    let removed = sam.signed(&cell, Method::DELETE, &path, None).await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    let asker = TestClient::new_account(&cell).await;
    assert_eq!(ask(&cell, &asker, "sam").await.0, StatusCode::ACCEPTED);
    assert_eq!(requests(&mailbox(&cell, &sam).await).len(), 1);
    assert!(mailbox(&cell, &agent).await.is_empty());
    let held = cell
        .state
        .store
        .held(lost.mailbox_id(&cell).await)
        .await
        .unwrap();
    assert_eq!(held.oldest, None);
}

#[tokio::test]
async fn request_wakes_a_followed_stream() {
    let cell = TestCell::start().await;
    let sam = holder(&cell, "sam").await;
    let mut body = stream(&cell, &sam, "").await;
    assert!(open_turns(&cell, sam.mailbox_id(&cell).await, true).await);
    // The stream has read the empty mailbox and waits: only a wake brings
    // the request.
    no_line_within(&mut body, 50).await;
    let asker = TestClient::new_account(&cell).await;
    let (status, sealed) = ask(&cell, &asker, "sam").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let line = next_line(&mut body).await;
    assert_eq!(line["kind"], "request");
    assert_eq!(line["ciphertext"], b64url(&sealed));
}

#[tokio::test]
async fn request_to_unknown_handle_is_202_and_queues_nothing() {
    let cell = TestCell::start().await;
    let sam = holder(&cell, "sam").await;
    let asker = TestClient::new_account(&cell).await;
    for handle in ["nobody", "Not-A-Handle"] {
        assert_eq!(ask(&cell, &asker, handle).await.0, StatusCode::ACCEPTED);
    }
    assert!(mailbox(&cell, &sam).await.is_empty());
}

#[tokio::test]
async fn sealed_of_wrong_size_is_422() {
    let cell = TestCell::start().await;
    holder(&cell, "sam").await;
    let asker = TestClient::new_account(&cell).await;
    let wrong = [
        b64url(&random_bytes(511)),
        b64url(&random_bytes(513)),
        "not base64url!".to_owned(),
    ];
    for handle in ["sam", "nobody"] {
        for sealed in &wrong {
            let answered = ask_with(&cell, &asker, handle, sealed).await;
            assert_eq!(answered.status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(answered.json()["detail"], "sealed has the wrong size");
        }
    }
}

#[tokio::test]
async fn unsigned_request_is_401() {
    let cell = TestCell::start().await;
    let sam = holder(&cell, "sam").await;
    let body = json!({"handle": "sam", "sealed": b64url(&random_bytes(512))});
    let answered = cell.send(post_json(REQUESTS, &body)).await;
    assert_eq!(answered.status, StatusCode::UNAUTHORIZED);
    assert!(mailbox(&cell, &sam).await.is_empty());
}

#[tokio::test]
async fn request_by_an_agent_is_403() {
    let cell = TestCell::start().await;
    let sam = holder(&cell, "sam").await;
    let sponsor = TestClient::new_account(&cell).await;
    let agent = sponsor.store_agent(&cell, None).await;
    assert_eq!(ask(&cell, &agent, "sam").await.0, StatusCode::FORBIDDEN);
    assert!(mailbox(&cell, &sam).await.is_empty());
}

#[tokio::test]
async fn too_many_requests_from_one_account_are_429() {
    let cell = TestCell::start_limited().await;
    holder(&cell, "sam").await;
    for handle in ["sam", "nobody"] {
        let asker = TestClient::new_account(&cell).await;
        for _ in 0..20 {
            assert_eq!(ask(&cell, &asker, handle).await.0, StatusCode::ACCEPTED);
        }
        assert_eq!(
            ask(&cell, &asker, handle).await.0,
            StatusCode::TOO_MANY_REQUESTS
        );
    }
}

#[tokio::test]
async fn the_limit_comes_before_the_size_check() {
    let cell = TestCell::start_limited().await;
    holder(&cell, "sam").await;
    let short = b64url(&random_bytes(511));
    for handle in ["sam", "nobody"] {
        let asker = TestClient::new_account(&cell).await;
        for _ in 0..20 {
            let answered = ask_with(&cell, &asker, handle, &short).await;
            assert_eq!(answered.status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        let answered = ask_with(&cell, &asker, handle, &short).await;
        assert_eq!(answered.status, StatusCode::TOO_MANY_REQUESTS);
    }
}

#[tokio::test]
async fn one_network_asks_strangers_60_times_at_once() {
    let cell = TestCell::start_limited().await;
    holder(&cell, "sam").await;
    let mut answers = Vec::new();
    for _ in 0..4 {
        let asker = TestClient::new_account(&cell).await;
        for _ in 0..16 {
            answers.push(ask(&cell, &asker, "nobody").await.0);
        }
    }
    let accepted = answers
        .iter()
        .filter(|s| **s == StatusCode::ACCEPTED)
        .count();
    assert_eq!(accepted, 60);
    assert!(
        answers[60..]
            .iter()
            .all(|s| *s == StatusCode::TOO_MANY_REQUESTS)
    );
}

#[tokio::test]
async fn a_mailbox_keeps_the_newest_hundred_requests() {
    let cell = TestCell::start().await;
    let sam = holder(&cell, "sam").await;
    let asker = TestClient::new_account(&cell).await;
    let mut sent = Vec::new();
    for _ in 0..103 {
        let (status, sealed) = ask(&cell, &asker, "sam").await;
        assert_eq!(status, StatusCode::ACCEPTED);
        sent.push(b64url(&sealed));
    }
    let lines = mailbox(&cell, &sam).await;
    let kept: Vec<&str> = requests(&lines)
        .iter()
        .map(|line| line["ciphertext"].as_str().unwrap())
        .collect();
    assert_eq!(
        kept,
        sent[3..].iter().map(String::as_str).collect::<Vec<_>>()
    );
    let held = cell
        .state
        .store
        .held(sam.mailbox_id(&cell).await)
        .await
        .unwrap();
    assert_eq!(held.oldest, Some(4));
}
