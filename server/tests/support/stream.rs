//! A mailbox stream as a test reads it (docs/guidelines/delivery.md D5, D6,
//! D7): a signed read with its body unread, the next line of it, and an
//! item queued the way every sender queues one.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Response, StatusCode};
use flare_server::api::delivery::mailbox::ItemKind;
use flare_server::service;
use flare_server::service::stream::Reader;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::time::timeout;

use super::TestCell;
use super::client::{Signing, TestClient};

pub const MAILBOX: &str = "/v1/mailbox";
/// Longer than a line ever takes: a wait that reaches it has failed.
pub const LONG: Duration = Duration::from_secs(2);

/// A signed read of `client`'s mailbox, with the response body unread.
pub async fn open(cell: &TestCell, client: &TestClient, query: &str) -> Response<Body> {
    let nonce = client.nonce(cell).await;
    let with = Signing {
        keyid: client.id(),
        nonce: &nonce,
        created: cell.clock.unix(),
    };
    let path = format!("{MAILBOX}{query}");
    let request = client.request(cell, Method::GET, &path, None, &with);
    cell.call(request).await
}

/// The same, as the stream of a 200.
pub async fn stream(cell: &TestCell, client: &TestClient, query: &str) -> Body {
    let response = open(cell, client, query).await;
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body()
}

/// The next line of the stream, which must come within two seconds.
pub async fn next_line(body: &mut Body) -> Value {
    let frame = timeout(LONG, body.frame()).await.expect("a line in time");
    let data = frame.expect("the stream is open").unwrap();
    let data = data.into_data().unwrap();
    assert_eq!(data.last(), Some(&b'\n'));
    serde_json::from_slice(&data).unwrap()
}

/// The sequence numbers of the next `n` lines, which must all be items.
pub async fn next_seqs(body: &mut Body, n: usize) -> Vec<u64> {
    let mut seqs = Vec::with_capacity(n);
    for _ in 0..n {
        let line = next_line(body).await;
        assert_eq!(line["type"], "item", "{line}");
        seqs.push(line["seq"].as_u64().unwrap());
    }
    seqs
}

pub async fn no_line_within(body: &mut Body, millis: u64) {
    let waited = timeout(Duration::from_millis(millis), body.frame()).await;
    assert!(waited.is_err(), "the stream wrote a line or ended");
}

/// The stream says `reset`.
pub async fn resets(body: &mut Body) {
    assert_eq!(next_line(body).await, json!({"type": "reset"}));
}

/// The stream says `end` and then the body closes.
pub async fn ends(body: &mut Body) {
    assert_eq!(next_line(body).await, json!({"type": "end"}));
    closes(body).await;
}

/// The body closes with no further line.
pub async fn closes(body: &mut Body) {
    let end = timeout(LONG, body.frame()).await.expect("the body closes");
    assert!(end.is_none());
}

/// Whether the mailbox's `is_open` turns to `wanted` within a second.
pub async fn open_turns(cell: &TestCell, mailbox_id: i64, wanted: bool) -> bool {
    for _ in 0..100 {
        if cell.state.streams.is_open(&mailbox_id) == wanted {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

/// A new account's device, its mailbox, and `n` messages queued for it.
pub async fn device_with(cell: &TestCell, n: u8) -> (TestClient, i64) {
    let client = TestClient::new_account(cell).await;
    let mailbox_id = client.mailbox_id(cell).await;
    for byte in 0..n {
        queue(cell, mailbox_id, &[byte]).await;
    }
    (client, mailbox_id)
}

/// Queues one message the way every sender does: stored, then announced.
pub async fn queue(cell: &TestCell, mailbox_id: i64, bytes: &[u8]) -> u64 {
    let (kind, bytes) = (ItemKind::Message, bytes.to_vec());
    let queued = service::mailbox::enqueue(&cell.state, mailbox_id, kind, None, bytes);
    queued.await.unwrap()
}

/// Who a stream opened without the handler reads as.
pub fn reader(client: &TestClient, mailbox_id: i64) -> Reader {
    Reader {
        device_id: client.id().parse().unwrap(),
        mailbox_id,
    }
}
