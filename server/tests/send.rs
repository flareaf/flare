//! Sending to a group (docs/guidelines/delivery.md D5, D8, D9;
//! ARCHITECTURE.md §5): one message reaches every member mailbox once,
//! whoever sent it, a retry delivers nothing more, and only the group's
//! current token sends.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::task::Poll;

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode, header};
use flare_server::address::GroupId;
use flare_server::service;
use serde_json::{Value, json};
use support::client::{TestClient, b64url, random_bytes};
use support::group::{TestGroup, claimed_refs, kinds, mailbox, welcome};
use support::stream::{next_line, no_line_within, queue, stream};
use support::{TestCell, TestResponse};

/// A message as a member sends it: not signed, the bytes as they are, the
/// group's token and an `Idempotency-Key`.
fn message(group: &TestGroup, key: &str, bytes: &[u8]) -> Request<Body> {
    let path = format!("/v1/groups/{}/messages", group.group_id);
    let request = Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
        .header(header::CONTENT_TYPE, "message/mls")
        .header("idempotency-key", key);
    request.body(Body::from(bytes.to_vec())).unwrap()
}

async fn send(cell: &TestCell, group: &TestGroup, key: &str, bytes: &[u8]) -> TestResponse {
    cell.send(message(group, key, bytes)).await
}

/// A cell, an account's device on it, and a group that device opened.
async fn group_of_one() -> (TestCell, TestClient, TestGroup) {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let group = TestGroup::create(&cell, &creator).await;
    (cell, creator, group)
}

/// The ciphertext of each `message` item `client`'s mailbox holds.
async fn messages(cell: &TestCell, client: &TestClient) -> Vec<Value> {
    let lines = mailbox(cell, client).await;
    let sent = lines.into_iter().filter(|line| line["kind"] == "message");
    sent.map(|line| line["ciphertext"].clone()).collect()
}

/// The one answer to a token that proves nothing.
fn refused(response: &TestResponse) {
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    let problem = json!({"type": "about:blank", "title": "Unauthorized",
        "status": 401, "code": "delivery_token", "detail": "delivery token"});
    assert_eq!(response.json(), problem);
}

fn detail(response: &TestResponse) -> String {
    response.json()["detail"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn message_reaches_every_member_mailbox() {
    let (cell, creator, mut group) = group_of_one().await;
    let laptop = creator.add_device(&cell).await;
    let other = TestClient::new_account(&cell).await;
    let added = group.add(&cell, &[&laptop, &other]).await;
    assert_eq!(added.status, StatusCode::OK);

    let bytes = random_bytes(200);
    let sent = send(&cell, &group, "key", &bytes).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    assert!(sent.body.is_empty());
    // The sender's own device too: the cell cannot tell which one sent.
    for client in [&creator, &laptop, &other] {
        let lines = mailbox(&cell, client).await;
        let last = lines.last().unwrap();
        assert_eq!(last["kind"], "message");
        assert_eq!(last["group_id"], group.group_id);
        assert_eq!(last["ciphertext"], b64url(&bytes));
        assert_eq!(messages(&cell, client).await.len(), 1);
    }
}

#[tokio::test]
async fn a_device_with_two_references_gets_the_message_once() {
    let (cell, _creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    let mut refs = claimed_refs(&cell, &member).await;
    refs.extend(claimed_refs(&cell, &member).await);
    let added = group
        .commit(&cell, vec![welcome(&refs, b"welcome")], &[])
        .await;
    assert_eq!(added.status, StatusCode::OK);
    for key in ["one", "two"] {
        let sent = send(&cell, &group, key, key.as_bytes()).await;
        assert_eq!(sent.status, StatusCode::ACCEPTED);
    }
    let both = [b64url(b"one"), b64url(b"two")];
    assert_eq!(messages(&cell, &member).await, both);
}

#[tokio::test]
async fn open_stream_receives_the_message() {
    let (cell, _creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    assert_eq!(group.add(&cell, &[&member]).await.status, StatusCode::OK);
    let mut body = stream(&cell, &member, "").await;
    assert_eq!(next_line(&mut body).await["kind"], "welcome");
    no_line_within(&mut body, 50).await;

    let sent = send(&cell, &group, "key", b"hello").await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    let line = next_line(&mut body).await;
    assert_eq!(line["kind"], "message");
    assert_eq!(line["ciphertext"], b64url(b"hello"));
}

#[tokio::test]
async fn a_send_whose_request_is_dropped_still_reaches_the_stream() {
    let (cell, creator, group) = group_of_one().await;
    let mut body = stream(&cell, &creator, "").await;
    // A line read before the send: the stream has read once and waits, so
    // only a wake can bring the next.
    queue(&cell, creator.mailbox_id(&cell).await, b"sentinel").await;
    assert_eq!(
        next_line(&mut body).await["ciphertext"],
        b64url(b"sentinel")
    );
    no_line_within(&mut body, 50).await;

    // A sender that hangs up: its send is polled once, which starts the
    // write, and is then dropped, as a handler is when its client goes.
    let group_id: GroupId = group.group_id.parse().unwrap();
    let bytes = Bytes::from_static(b"sent");
    let sent = service::fanout::send(&cell.state, group_id, "dropped".to_owned(), bytes);
    let mut sent = Box::pin(sent);
    let first = std::future::poll_fn(|cx| Poll::Ready(sent.as_mut().poll(cx))).await;
    assert!(first.is_pending());
    drop(sent);
    // The message is queued either way; what must not be lost is the wake.
    assert_eq!(next_line(&mut body).await["ciphertext"], b64url(b"sent"));
}

#[tokio::test]
async fn wrong_token_is_401() {
    let (cell, creator, group) = group_of_one().await;
    let stranger = TestGroup {
        token: random_bytes(32).try_into().unwrap(),
        ..group
    };
    refused(&send(&cell, &stranger, "key", b"hello").await);
    assert!(mailbox(&cell, &creator).await.is_empty());
}

#[tokio::test]
async fn missing_bearer_is_401() {
    let (cell, _creator, group) = group_of_one().await;
    let mut bare = message(&group, "key", b"hello");
    bare.headers_mut().remove(header::AUTHORIZATION);
    refused(&cell.send(bare).await);
    // A bearer that is not 32 bytes of base64url is no token either.
    let mut short = message(&group, "key", b"hello");
    let value = format!("Bearer {}", b64url(&group.token[..31]));
    let headers = short.headers_mut();
    headers.insert(header::AUTHORIZATION, value.parse().unwrap());
    refused(&cell.send(short).await);
}

#[tokio::test]
async fn unknown_group_is_401() {
    let (cell, _creator, group) = group_of_one().await;
    // The same answer as for a wrong token: a group id cannot be probed.
    let nowhere = TestGroup {
        group_id: GroupId::new("cell.test").unwrap().to_string(),
        ..group
    };
    refused(&send(&cell, &nowhere, "key", b"hello").await);
}

#[tokio::test]
async fn a_group_of_another_cell_is_404() {
    let (cell, _creator, group) = group_of_one().await;
    let elsewhere = TestGroup {
        group_id: group.group_id.replace("@cell.test", "@other.test"),
        ..group
    };
    let response = send(&cell, &elsewhere, "key", b"hello").await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_eq!(detail(&response), "group");
}

#[tokio::test]
async fn oversize_is_413() {
    let (cell, creator, group) = group_of_one().await;
    let over = vec![0u8; cell.state.config.max_message_bytes + 1];
    let response = send(&cell, &group, "key", &over).await;
    assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(detail(&response), "larger than a message may be");
    assert!(mailbox(&cell, &creator).await.is_empty());
}

#[tokio::test]
async fn body_at_the_limit_is_202() {
    let (cell, creator, group) = group_of_one().await;
    let most = vec![0u8; cell.state.config.max_message_bytes];
    let response = send(&cell, &group, "key", &most).await;
    assert_eq!(response.status, StatusCode::ACCEPTED);
    assert_eq!(messages(&cell, &creator).await, [b64url(&most)]);
}

#[tokio::test]
async fn empty_body_is_422() {
    let (cell, creator, group) = group_of_one().await;
    let response = send(&cell, &group, "key", b"").await;
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(detail(&response), "empty message");
    assert!(mailbox(&cell, &creator).await.is_empty());
}

#[tokio::test]
async fn missing_idempotency_key_is_422() {
    let (cell, creator, group) = group_of_one().await;
    let mut bare = message(&group, "key", b"hello");
    bare.headers_mut().remove("idempotency-key");
    let response = cell.send(bare).await;
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(detail(&response), "idempotency key");
    assert!(mailbox(&cell, &creator).await.is_empty());
}

#[tokio::test]
async fn send_with_the_previous_epochs_token_is_409() {
    let (cell, creator, mut group) = group_of_one().await;
    let behind = group.clone();
    let moved = group.commit(&cell, Vec::new(), &[]).await;
    assert_eq!(moved.status, StatusCode::OK);
    // One commit behind: told to catch up, and nothing is queued.
    let late = send(&cell, &behind, "key", b"hello").await;
    assert_eq!(late.status, StatusCode::CONFLICT);
    assert_eq!(kinds(&mailbox(&cell, &creator).await), ["commit"]);
    // Sent again with the token it then learns, under the same key.
    let sent = send(&cell, &group, "key", b"hello").await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    assert_eq!(messages(&cell, &creator).await, [b64url(b"hello")]);

    // Two commits behind, the token is a stranger's.
    let moved = group.commit(&cell, Vec::new(), &[]).await;
    assert_eq!(moved.status, StatusCode::OK);
    refused(&send(&cell, &behind, "other", b"hello").await);
}

#[tokio::test]
async fn retry_with_same_key_delivers_once() {
    let (cell, creator, mut group) = group_of_one().await;
    let member = TestClient::new_account(&cell).await;
    assert_eq!(group.add(&cell, &[&member]).await.status, StatusCode::OK);
    for _ in 0..2 {
        let sent = send(&cell, &group, "again", b"hello").await;
        assert_eq!(sent.status, StatusCode::ACCEPTED);
    }
    for client in [&creator, &member] {
        assert_eq!(messages(&cell, client).await, [b64url(b"hello")]);
    }
    // The key is the group's: the same one in another group is another
    // message.
    let other = TestGroup::create(&cell, &creator).await;
    let sent = send(&cell, &other, "again", b"elsewhere").await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    let both = [b64url(b"hello"), b64url(b"elsewhere")];
    assert_eq!(messages(&cell, &creator).await, both);
}
